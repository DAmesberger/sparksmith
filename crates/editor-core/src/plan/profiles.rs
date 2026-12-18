//! Pure net electrical characterization (`docs/design/autorouter.md` §3.2, Slice P1).
//!
//! [`compute_net_profiles`] derives a [`NetProfilesReport`] from a [`Project`]'s
//! nets, resolved active pin functions, declared `PinElectrical` ratings,
//! typed `Resource.interface` / `Role.interface_role` references, net classes,
//! confirmed per-net overrides, differential pairs, ties, and stackup impedance
//! derivations.
//!
//! Basis discipline (Decision 16):
//! - [`FieldBasis::Declared`]: explicitly stated on a pin function, resource,
//!   net class, differential pair, power port, tie, or confirmed override.
//! - [`FieldBasis::Derived`]: computed from declared facts by a named rule
//!   (source/sink topology, rail load current sum, `impedance::derive`, or
//!   catalog targets for a declared interface).
//! - [`FieldBasis::Inferred`]: soft heuristic hint only (e.g. net name when no
//!   interface is declared); never drives a hard check or copper width.
//! - [`FieldBasis::Unknown`]: not stated and not derivable; emitted once in
//!   [`NetProfilesReport::unknowns`] when a planning stage depends on it.
use crate::functions::{
    ActiveOrigin, Direction, Drive, PinConfig, Requirement, Resolution, SignalKind,
};
use crate::ids::{Endpoint, Id, TerminalId};
use crate::instances::{self, ties};
use crate::layout::impedance;
use crate::library::ComponentDefinition;
use crate::library::standards;
use crate::library::tie::{JumperState, TiePurpose};
use crate::model::{CopperLayer, LabelKind, PowerStyle, Project, WireEnd};
use crate::nets;
use crate::rules::NetClassId;
use crate::rules::signal::{
    DiffPair, DiffPairId, HIGH_SPEED_EDGE_PS, HIGH_SPEED_RATE_KHZ, PairSuggestion, PairTarget,
    SignalClass,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Provenance basis of a [`ProfileField`] (`docs/design/autorouter.md` §3.2, Decision 16).
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum FieldBasis {
    /// Stated explicitly on a pin function, resource, net class, pair, tie or confirmed profile.
    Declared,
    /// Computed from declared facts by a named deterministic rule.
    Derived,
    /// Soft heuristic hint (e.g. net name) — never drives a hard check or copper width.
    Inferred,
    /// Not stated and cannot be derived from declared facts.
    #[default]
    Unknown,
}

impl FieldBasis {
    /// Whether this basis may drive a hard check or copper width (Decision 16).
    pub const fn may_drive_check(self) -> bool {
        matches!(self, Self::Declared | Self::Derived)
    }
}

/// One characterized property on a net or pair profile, carrying its
/// [`FieldBasis`] and human-readable provenance `source`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ProfileField<T> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<T>,
    pub basis: FieldBasis,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

impl<T> Default for ProfileField<T> {
    fn default() -> Self {
        Self::unknown("")
    }
}

impl<T> ProfileField<T> {
    pub fn declared(value: T, source: impl Into<String>) -> Self {
        Self {
            value: Some(value),
            basis: FieldBasis::Declared,
            source: source.into(),
        }
    }

    pub fn derived(value: T, source: impl Into<String>) -> Self {
        Self {
            value: Some(value),
            basis: FieldBasis::Derived,
            source: source.into(),
        }
    }

    pub fn inferred(value: T, source: impl Into<String>) -> Self {
        Self {
            value: Some(value),
            basis: FieldBasis::Inferred,
            source: source.into(),
        }
    }

    pub fn unknown(source: impl Into<String>) -> Self {
        Self {
            value: None,
            basis: FieldBasis::Unknown,
            source: source.into(),
        }
    }

    /// Return the value only when its basis is authoritative (`Declared` or `Derived`).
    pub fn authoritative(&self) -> Option<&T> {
        self.basis
            .may_drive_check()
            .then_some(self.value.as_ref())
            .flatten()
    }
}

/// High-level functional role of a net for floorplanning and routing order.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum NetRole {
    Power,
    Ground,
    Clock,
    DiffPair,
    HighSpeed,
    Analog,
    Digital,
    #[default]
    Unknown,
}

/// Impedance target on a net (single-ended and/or differential, Ω, with tolerance %).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ImpedanceTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_ended_ohms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_ohms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance_pct: Option<f64>,
}

/// Stackup-derived track or pair geometry on one copper layer (`impedance::derive`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct DerivedLayerGeometry {
    pub layer: CopperLayer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_width_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair_gap_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z0_ohms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zdiff_ohms: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

impl From<impedance::Derived> for DerivedLayerGeometry {
    fn from(d: impedance::Derived) -> Self {
        Self {
            layer: d.layer,
            width_mm: d.width,
            pair_width_mm: d.pair_width,
            pair_gap_mm: d.pair_gap,
            z0_ohms: d.z0,
            zdiff_ohms: d.zdiff,
            problems: d.problems,
        }
    }
}

/// Active pin facts observed on one connected terminal of a net.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PinSummary {
    pub instance: Id,
    pub designator: String,
    pub terminal: TerminalId,
    pub terminal_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<SignalKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<Drive>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ActiveOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interface_role: Option<String>,
    /// Shown for visibility; speed grades stay opaque and never derive an edge rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_config: Option<PinConfig>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unresolved: bool,
}

/// Source/sink topology of a net, derived from its connected pins' active directions.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct NetTopology {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<Endpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sinks: Vec<Endpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passives: Vec<Endpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<Endpoint>,
    pub basis: FieldBasis,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

/// Deliberate net tie touching a net.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct NetTieLink {
    pub instance: Id,
    pub designator: String,
    pub purpose: TiePurpose,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partner_nets: Vec<Id>,
}

/// Electrical profile of one net (`docs/design/autorouter.md` §3.2).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct NetProfile {
    pub net: Id,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<NetClassId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_pair: Option<DiffPairId>,
    pub role: ProfileField<NetRole>,
    /// Unified electrical signal class (`layout::signal_class::classify_all_nets`).
    #[serde(default)]
    pub signal_class: SignalClass,
    /// Nominal / operating voltage, millivolts.
    pub voltage_mv: ProfileField<i64>,
    /// Declared voltage range `(min_mv, max_mv)` when pins state bounds.
    pub voltage_range_mv: ProfileField<(i64, i64)>,
    /// Maximum current, microamps (declared on net/class/pin, or derived sum of loads).
    pub current_max_ua: ProfileField<u32>,
    /// Highest toggle or bit rate, kilohertz.
    pub max_rate_khz: ProfileField<u64>,
    /// Fastest rise/fall edge time, picoseconds.
    pub min_edge_ps: ProfileField<u32>,
    /// Interface catalog id (e.g. `"usb2"`, `"i2c"`).
    pub interface: ProfileField<String>,
    /// Role id within the interface (e.g. `"dp"`, `"sda"`).
    pub interface_role: ProfileField<String>,
    pub impedance: ProfileField<ImpedanceTarget>,
    pub max_length_mm: ProfileField<f64>,
    pub max_skew_mm: ProfileField<f64>,
    pub max_vias: ProfileField<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drives: Vec<Drive>,
    pub topology: NetTopology,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived_layers: Vec<DerivedLayerGeometry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ties: Vec<NetTieLink>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete_interface: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<PinSummary>,
}

/// Electrical profile of one declared differential pair.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PairProfile {
    pub pair: DiffPairId,
    pub name: String,
    pub positive: Id,
    pub negative: Id,
    pub positive_name: String,
    pub negative_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<NetClassId>,
    pub interface: ProfileField<String>,
    pub diff_impedance_ohms: ProfileField<f64>,
    pub tolerance_pct: ProfileField<f64>,
    pub max_rate_khz: ProfileField<u64>,
    pub max_length_mm: ProfileField<f64>,
    pub max_skew_mm: ProfileField<f64>,
    pub max_vias: ProfileField<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived_layers: Vec<DerivedLayerGeometry>,
}

/// One unknown electrical fact that a planning stage needs (`assist.ask`).
/// Deduplicated by `(net, pair, field)` so each missing fact is listed once.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
pub struct NetUnknown {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<DiffPairId>,
    pub net_name: String,
    pub field: String,
    pub reason: String,
}

/// Complete net-characterization report for a [`Project`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct NetProfilesReport {
    pub nets: Vec<NetProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairs: Vec<PairProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknowns: Vec<NetUnknown>,
}

impl NetProfilesReport {
    /// Look up the computed profile of net `id`.
    pub fn net(&self, id: Id) -> Option<&NetProfile> {
        self.nets.iter().find(|n| n.net == id)
    }

    /// Look up the computed profile of differential pair `id`.
    pub fn pair(&self, id: DiffPairId) -> Option<&PairProfile> {
        self.pairs.iter().find(|p| p.pair == id)
    }

    /// Look up the differential pair profile that contains `net` as either half.
    pub fn pair_for_net(&self, net: Id) -> Option<&PairProfile> {
        self.pairs
            .iter()
            .find(|p| p.positive == net || p.negative == net)
    }

    /// Every unknown recorded for `net`.
    pub fn unknowns_for_net(&self, net: Id) -> Vec<&NetUnknown> {
        self.unknowns
            .iter()
            .filter(|u| u.net == Some(net))
            .collect()
    }
}

#[derive(Clone, Copy)]
struct CatalogSnapshot<'a> {
    display_name: &'a str,
    target: Option<&'a PairTarget>,
    single_ended_ohms: Option<f64>,
    max_rate_khz: Option<u64>,
    max_length_mm: Option<f64>,
    max_skew_mm: Option<f64>,
    max_vias: Option<u16>,
}

fn lookup_catalog<'a>(
    catalog: Option<&'a crate::rules::signal::PairCatalog>,
    id: &str,
) -> Option<CatalogSnapshot<'a>> {
    let entry = catalog?.interface_by_id(id)?;
    Some(CatalogSnapshot {
        display_name: entry.display_name().unwrap_or("catalog"),
        target: entry.target.as_ref(),
        single_ended_ohms: entry.single_ended_ohms,
        max_rate_khz: entry.max_rate_khz,
        max_length_mm: entry.max_length_nm.map(crate::units::Nm::to_mm_f64),
        max_skew_mm: entry.max_skew_nm.map(crate::units::Nm::to_mm_f64),
        max_vias: entry.max_vias,
    })
}

struct InstanceResolved<'a> {
    designator: &'a str,
    component: &'a ComponentDefinition,
    resolution: Option<Resolution>,
    pin_config: &'a crate::functions::PinConfigs,
}

/// Pure net-characterization evaluator (`docs/design/autorouter.md` §3.2, Slice P1).
///
/// Walks every net in `project.nets`, resolves its connected terminals' active
/// functions, declared `PinElectrical` ratings, `Resource.interface` /
/// `Role.interface_role`, net classes, confirmed per-net overrides, differential
/// pairs, ties and stackup impedance derivations. Never panics when standards
/// are unloaded or when parts lack the P1 extensions.
pub fn compute_net_profiles(project: &Project) -> NetProfilesReport {
    let std_ctx = standards::get().ok();
    let catalog = std_ctx.as_ref().map(|s| &s.pairs);

    // Pre-resolve every instance's component and active functions once.
    let mut resolved_instances: BTreeMap<Id, InstanceResolved<'_>> = BTreeMap::new();
    for inst in project.instances.iter() {
        let Some(comp) = project.library.component(inst.component) else {
            continue;
        };
        let resolution = instances::function_resolution(&project.library, inst).ok();
        resolved_instances.insert(
            inst.id,
            InstanceResolved {
                designator: &inst.designator,
                component: &comp.definition,
                resolution,
                pin_config: &inst.pin_config,
            },
        );
    }

    // Power port styles attached to each net (declarative schematic symbols).
    let (ground_port_nets, supply_port_nets) = classify_power_ports(project);

    // Closed ties touching each net.
    let tie_links = collect_tie_links(project);

    // Soft differential-pair suggestions from the catalog (strictly `Inferred`!).
    let suggestions: Vec<PairSuggestion> = catalog
        .map(|cat| {
            cat.suggest(
                &project.rules,
                project.nets.iter().map(|n| (n.id, n.name.as_str())),
            )
        })
        .unwrap_or_default();

    let mut net_profiles = Vec::with_capacity(project.nets.len());
    let mut unknown_keys: BTreeSet<(Option<Id>, Option<DiffPairId>, String)> = BTreeSet::new();
    let mut unknowns: Vec<NetUnknown> = Vec::new();

    let mut push_unknown =
        |net: Option<Id>, pair: Option<DiffPairId>, net_name: &str, field: &str, reason: String| {
            let key = (net, pair, field.to_owned());
            if unknown_keys.insert(key) {
                unknowns.push(NetUnknown {
                    net,
                    pair,
                    net_name: net_name.to_owned(),
                    field: field.to_owned(),
                    reason,
                });
            }
        };

    // Evaluate nets in deterministic ID order.
    let signal_classes = crate::layout::signal_class::classify_all_nets(project);
    let mut sorted_nets: Vec<&crate::model::Net> = project.nets.iter().collect();
    sorted_nets.sort_by_key(|n| n.id);

    for net in &sorted_nets {
        let signal_class = signal_classes
            .get(&net.id)
            .copied()
            .unwrap_or(SignalClass::SlowDigital);
        let profile = evaluate_net(
            project,
            net,
            signal_class,
            &resolved_instances,
            catalog,
            &suggestions,
            &ground_port_nets,
            &supply_port_nets,
            tie_links.get(&net.id).map(Vec::as_slice).unwrap_or(&[]),
            &mut push_unknown,
        );
        net_profiles.push(profile);
    }

    // Evaluate declared differential pairs in deterministic ID order.
    let net_by_id: BTreeMap<Id, &NetProfile> = net_profiles.iter().map(|p| (p.net, p)).collect();
    let mut sorted_pairs: Vec<&DiffPair> = project.rules.diff_pairs.iter().collect();
    sorted_pairs.sort_by_key(|p| p.id);

    let mut pair_profiles = Vec::with_capacity(sorted_pairs.len());
    for pair in sorted_pairs {
        let pp = evaluate_pair(project, pair, &net_by_id, catalog, &mut push_unknown);
        pair_profiles.push(pp);
    }

    NetProfilesReport {
        nets: net_profiles,
        pairs: pair_profiles,
        unknowns,
    }
}

/// Partition nets carrying declarative `LabelKind::Power` ports into ground-style
/// (`PowerStyle::Ground`) and supply-style (`Bar` / `Arrow`).
fn classify_power_ports(project: &Project) -> (BTreeSet<Id>, BTreeSet<Id>) {
    let mut ground = BTreeSet::new();
    let mut supply = BTreeSet::new();
    for (net_id, sources) in nets::name_sources(project) {
        for source in sources {
            if let WireEnd::Label(l) = source.end
                && let Some(label) = project.label(l.label)
                && let LabelKind::Power { style } = label.kind
            {
                match style {
                    PowerStyle::Ground => {
                        ground.insert(net_id);
                    }
                    PowerStyle::Bar | PowerStyle::Arrow => {
                        supply.insert(net_id);
                    }
                }
            }
        }
    }
    (ground, supply)
}

/// Map each net ID to the closed deliberate ties touching it.
fn collect_tie_links(project: &Project) -> BTreeMap<Id, Vec<NetTieLink>> {
    let mut map: BTreeMap<Id, Vec<NetTieLink>> = BTreeMap::new();
    for row in ties::rows(project) {
        if row.state != JumperState::Closed {
            continue;
        }
        let touched: BTreeSet<Id> = row.ends.values().copied().flatten().collect();
        for &net_id in &touched {
            let partner_nets: Vec<Id> = touched.iter().copied().filter(|&n| n != net_id).collect();
            map.entry(net_id).or_default().push(NetTieLink {
                instance: row.instance,
                designator: row.designator.clone(),
                purpose: row.purpose,
                partner_nets,
            });
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
fn evaluate_net(
    project: &Project,
    net: &crate::model::Net,
    signal_class: SignalClass,
    instances: &BTreeMap<Id, InstanceResolved<'_>>,
    catalog: Option<&crate::rules::signal::PairCatalog>,
    suggestions: &[PairSuggestion],
    ground_port_nets: &BTreeSet<Id>,
    supply_port_nets: &BTreeSet<Id>,
    ties_on_net: &[NetTieLink],
    push_unknown: &mut impl FnMut(Option<Id>, Option<DiffPairId>, &str, &str, String),
) -> NetProfile {
    let class_id = project.rules.class_of(net.id, &net.name);
    let class_def = class_id.and_then(|id| project.rules.class(id));
    let class_name = class_def.map(|c| c.name.clone());
    let class_elec = class_def.and_then(|c| c.electrical.as_ref());
    let net_override = project.rules.net_profile(net.id);
    let diff_pair = project.rules.pair_of(net.id);

    let mut pins = Vec::with_capacity(net.terminals.len());
    let mut topology = NetTopology::default();
    let mut drives: Vec<Drive> = Vec::new();
    let mut incomplete_interface = false;
    let mut conflicts: Vec<String> = Vec::new();

    // Pin-level declared aggregates.
    let mut declared_interfaces: Vec<(String, String)> = Vec::new(); // (iface_id, pin_label)
    let mut declared_roles: Vec<(String, String, String)> = Vec::new(); // (iface_id, role_id, pin_label)
    let mut driver_voltages: Vec<(Option<i64>, Option<i64>, String)> = Vec::new();
    let mut all_voltages: Vec<(Option<i64>, Option<i64>, String)> = Vec::new();
    let mut power_input_loads: Vec<(String, Option<u32>, String)> = Vec::new();
    let mut power_output_currents: Vec<(u32, String)> = Vec::new();
    let mut signal_currents: Vec<(u32, String)> = Vec::new();
    let mut pin_rates: Vec<(u64, String)> = Vec::new();
    let mut pin_edges: Vec<(u32, String)> = Vec::new();
    let mut has_power_pin = false;
    let mut has_analog_pin = false;
    let mut has_digital_pin = false;

    for ep in &net.terminals {
        let Some(inst) = instances.get(&ep.instance) else {
            continue;
        };
        let Some(term) = inst.component.terminal(ep.terminal) else {
            continue;
        };
        let pin_ref = format!("{}.{}", inst.designator, term.name);
        let pin_config = inst.pin_config.get(&ep.terminal).cloned();

        let active = inst.resolution.as_ref().and_then(|r| r.active(ep.terminal));
        let is_unresolved = term.is_electrical()
            && (active.is_none()
                || inst
                    .resolution
                    .as_ref()
                    .is_some_and(|r| r.unresolved.contains(&ep.terminal)));

        if is_unresolved {
            topology.unresolved.push(*ep);
            pins.push(PinSummary {
                instance: ep.instance,
                designator: inst.designator.to_owned(),
                terminal: ep.terminal,
                terminal_name: term.name.clone(),
                function_label: None,
                direction: None,
                signal: None,
                drive: None,
                origin: None,
                interface: None,
                interface_role: None,
                pin_config,
                unresolved: true,
            });
            continue;
        }

        let Some(active) = active else {
            continue;
        };
        let func_def = term.functions().and_then(|tf| tf.function(active.function));

        // Topology classification from active direction.
        match active.direction {
            Direction::PowerOutput | Direction::Output => topology.sources.push(*ep),
            Direction::PowerInput | Direction::Input => topology.sinks.push(*ep),
            Direction::Bidirectional => {
                topology.sources.push(*ep);
                topology.sinks.push(*ep);
            }
            Direction::Passive => topology.passives.push(*ep),
        }

        if active.drive != Drive::None && !drives.contains(&active.drive) {
            drives.push(active.drive);
        }
        match active.signal {
            SignalKind::Power => has_power_pin = true,
            SignalKind::Analog => has_analog_pin = true,
            SignalKind::Digital => has_digital_pin = true,
            SignalKind::Unspecified => {}
        }

        // Typed Resource.interface / Role.interface_role + unmet required_when_used check.
        let mut pin_iface: Option<String> = None;
        let mut pin_iface_role: Option<String> = None;
        if let Some(rr) = func_def.and_then(|f| f.resource_role) {
            if let Some(res) = inst
                .component
                .resources
                .iter()
                .find(|r| r.id == rr.resource)
                && let Some(iface) = &res.interface
            {
                pin_iface = Some(iface.clone());
                declared_interfaces.push((iface.clone(), pin_ref.clone()));
                if let Some(role) = res.role(rr.role)
                    && let Some(ir) = &role.interface_role
                {
                    pin_iface_role = Some(ir.clone());
                    declared_roles.push((iface.clone(), ir.clone(), pin_ref.clone()));
                }
            }
            if inst.resolution.as_ref().is_some_and(|r| {
                r.incomplete.iter().any(|req| {
                    matches!(req, Requirement::RoleMissing { resource, .. } if *resource == rr.resource)
                })
            }) {
                incomplete_interface = true;
            }
        }

        // Pin electrical ratings.
        let elec = func_def.and_then(|f| f.electrical.as_ref());
        let pin_source = elec
            .and_then(|e| e.source.as_deref())
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("{pin_ref} ({s})"))
            .unwrap_or_else(|| pin_ref.clone());

        if let Some(e) = elec {
            if e.voltage_min_mv.is_some() || e.voltage_max_mv.is_some() {
                if matches!(active.direction, Direction::PowerOutput | Direction::Output) {
                    driver_voltages.push((e.voltage_min_mv, e.voltage_max_mv, pin_source.clone()));
                }
                all_voltages.push((e.voltage_min_mv, e.voltage_max_mv, pin_source.clone()));
            }
            if let Some(rate) = e.max_rate_khz {
                pin_rates.push((rate, pin_source.clone()));
            }
            if let Some(edge) = e.min_edge_ps {
                pin_edges.push((edge, pin_source.clone()));
            }
        }

        match active.direction {
            Direction::PowerInput => {
                power_input_loads.push((
                    pin_ref.clone(),
                    elec.and_then(|e| e.current_max_ua),
                    pin_source.clone(),
                ));
            }
            Direction::PowerOutput => {
                if let Some(ua) = elec.and_then(|e| e.current_max_ua) {
                    power_output_currents.push((ua, pin_source.clone()));
                }
            }
            Direction::Output | Direction::Bidirectional => {
                if let Some(ua) = elec.and_then(|e| e.current_max_ua) {
                    signal_currents.push((ua, pin_source.clone()));
                }
            }
            Direction::Input | Direction::Passive => {}
        }

        pins.push(PinSummary {
            instance: ep.instance,
            designator: inst.designator.to_owned(),
            terminal: ep.terminal,
            terminal_name: term.name.clone(),
            function_label: Some(active.label.clone()),
            direction: Some(active.direction),
            signal: Some(active.signal),
            drive: Some(active.drive),
            origin: Some(active.origin),
            interface: pin_iface,
            interface_role: pin_iface_role,
            pin_config,
            unresolved: false,
        });
    }

    if !topology.sources.is_empty() || !topology.sinks.is_empty() || !topology.passives.is_empty() {
        topology.basis = FieldBasis::Derived;
        topology.source = "derived from active pin directions".into();
    } else {
        topology.basis = FieldBasis::Unknown;
        topology.source = "no resolved pin functions on net".into();
    }

    // 1. Interface & interface_role resolution.
    let (interface, interface_role) = resolve_interface_and_role(
        net,
        net_override,
        class_def,
        class_elec,
        diff_pair,
        catalog,
        suggestions,
        &declared_interfaces,
        &declared_roles,
        &mut conflicts,
    );

    // Look up catalog entry ONLY when interface is Declared (never from Inferred!).
    let declared_catalog_entry = if interface.basis == FieldBasis::Declared {
        interface
            .value
            .as_deref()
            .and_then(|id| lookup_catalog(catalog, id))
    } else {
        None
    };

    // 2. Voltage resolution (millivolts).
    let (voltage_mv, voltage_range_mv) = resolve_voltage(
        net_override,
        class_def,
        class_elec,
        &driver_voltages,
        &all_voltages,
    );

    // 3. Rate (kHz) and edge time (ps).
    let max_rate_khz = resolve_rate(
        net_override,
        class_def,
        class_elec,
        &pin_rates,
        declared_catalog_entry,
    );
    let min_edge_ps = resolve_edge(net_override, class_def, class_elec, &pin_edges);

    // 4. Impedance target (strictly Declared / Derived from declared catalog, NEVER Inferred).
    let impedance_field = resolve_impedance(diff_pair, class_def, declared_catalog_entry);

    // 5. Catalog / class limits: max_length_mm, max_skew_mm, max_vias.
    let max_length_mm = resolve_max_length(project, net.id, diff_pair, declared_catalog_entry);
    let max_skew_mm = resolve_max_skew(class_def, declared_catalog_entry);
    let max_vias = resolve_max_vias(class_def, declared_catalog_entry);

    // 6. Net role classification (strict Decision 16 basis discipline).
    let role = resolve_role(
        net,
        diff_pair,
        declared_catalog_entry,
        &interface,
        &interface_role,
        &impedance_field,
        &max_rate_khz,
        &min_edge_ps,
        &voltage_mv,
        has_power_pin,
        has_analog_pin,
        has_digital_pin,
        ground_port_nets.contains(&net.id),
        supply_port_nets.contains(&net.id),
        ties_on_net,
        suggestions,
    );

    // 7. Current resolution (microamps): confirmed -> derived rail load sum -> pin rating.
    let is_power_rail = role.value == Some(NetRole::Power) && role.basis.may_drive_check();
    let current_max_ua = resolve_current(
        net_override,
        class_def,
        class_elec,
        is_power_rail,
        &power_input_loads,
        &power_output_currents,
        &signal_currents,
    );

    // 8. Stackup-derived layer geometry (ONLY when an authoritative impedance target exists).
    let derived_layers = derive_net_layers(project, class_id, diff_pair, &impedance_field);

    // 9. Record planning unknowns (each deduplicated once by `(net, pair, field)`).
    if !topology.unresolved.is_empty() {
        push_unknown(
            Some(net.id),
            None,
            &net.name,
            "active_function",
            format!(
                "{} electrical terminal(s) on net '{}' have no active function selected",
                topology.unresolved.len(),
                net.name
            ),
        );
    }
    if incomplete_interface {
        push_unknown(
            Some(net.id),
            None,
            &net.name,
            "interface_requirement",
            format!(
                "Peripheral connected to net '{}' has unmet required_when_used role(s)",
                net.name
            ),
        );
    }
    if is_power_rail {
        if current_max_ua.basis == FieldBasis::Unknown {
            let missing_loads: Vec<&str> = power_input_loads
                .iter()
                .filter(|(_, ua, _)| ua.is_none())
                .map(|(pin, _, _)| pin.as_str())
                .collect();
            let reason = if !missing_loads.is_empty() {
                format!(
                    "Power rail '{}' has load(s) missing declared current_max_ua: {}",
                    net.name,
                    missing_loads.join(", ")
                )
            } else {
                format!("Power rail '{}' has no declared current_max_ua", net.name)
            };
            push_unknown(Some(net.id), None, &net.name, "current_max_ua", reason);
        }
        if voltage_mv.basis == FieldBasis::Unknown && voltage_range_mv.basis == FieldBasis::Unknown
        {
            push_unknown(
                Some(net.id),
                None,
                &net.name,
                "voltage_mv",
                format!("Power rail '{}' has no declared voltage_mv", net.name),
            );
        }
    }

    NetProfile {
        net: net.id,
        name: net.name.clone(),
        class: class_id,
        class_name,
        diff_pair: diff_pair.map(|p| p.id),
        role,
        signal_class,
        voltage_mv,
        voltage_range_mv,
        current_max_ua,
        max_rate_khz,
        min_edge_ps,
        interface,
        interface_role,
        impedance: impedance_field,
        max_length_mm,
        max_skew_mm,
        max_vias,
        drives,
        topology,
        derived_layers,
        ties: ties_on_net.to_vec(),
        incomplete_interface,
        conflicts,
        pins,
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_interface_and_role(
    net: &crate::model::Net,
    net_override: Option<&crate::rules::ConfirmedElectrical>,
    class_def: Option<&crate::rules::NetClass>,
    class_elec: Option<&crate::rules::ConfirmedElectrical>,
    diff_pair: Option<&DiffPair>,
    catalog: Option<&crate::rules::signal::PairCatalog>,
    suggestions: &[PairSuggestion],
    declared_interfaces: &[(String, String)],
    declared_roles: &[(String, String, String)],
    conflicts: &mut Vec<String>,
) -> (ProfileField<String>, ProfileField<String>) {
    // Declared interface precedence: per-net override > class electrical > pin Resource.interface > DiffPair.target.
    let mut iface_field = ProfileField::unknown("");
    let mut role_field = ProfileField::unknown("");

    if let Some(ov) = net_override
        && let Some(iface) = &ov.interface
    {
        iface_field = ProfileField::declared(iface.clone(), ov.source.clone());
    } else if let (Some(c), Some(ce)) = (class_def, class_elec)
        && let Some(iface) = &ce.interface
    {
        iface_field = ProfileField::declared(
            iface.clone(),
            format!("net class {} ({})", c.name, ce.source),
        );
    } else if !declared_interfaces.is_empty() {
        let unique: BTreeSet<&str> = declared_interfaces
            .iter()
            .map(|(id, _)| id.as_str())
            .collect();
        if unique.len() == 1 {
            let id = (*unique.iter().next().unwrap_or(&"")).to_owned();
            let pins: Vec<&str> = declared_interfaces
                .iter()
                .map(|(_, p)| p.as_str())
                .collect();
            iface_field = ProfileField::declared(id, format!("pin resource ({})", pins.join(", ")));
        } else {
            let parts: Vec<String> = declared_interfaces
                .iter()
                .map(|(id, p)| format!("{p}={id}"))
                .collect();
            conflicts.push(format!(
                "Pins on net '{}' declare conflicting interfaces: {}",
                net.name,
                parts.join(", ")
            ));
            iface_field = ProfileField::unknown("conflicting pin interface declarations");
        }
    } else if let Some(pair) = diff_pair
        && let Some(target) = &pair.target
    {
        let id = catalog
            .and_then(|cat| cat.interface_by_target_name(&target.interface))
            .and_then(|entry| entry.id.clone())
            .unwrap_or_else(|| target.interface.clone());
        iface_field = ProfileField::declared(id, target.source.clone());
    }

    // Declared role precedence: per-net override > class electrical > pin Role.interface_role.
    if let Some(ov) = net_override
        && let Some(r) = &ov.role
    {
        role_field = ProfileField::declared(r.clone(), ov.source.clone());
    } else if let (Some(c), Some(ce)) = (class_def, class_elec)
        && let Some(r) = &ce.role
    {
        role_field =
            ProfileField::declared(r.clone(), format!("net class {} ({})", c.name, ce.source));
    } else if !declared_roles.is_empty() && conflicts.is_empty() {
        let unique_roles: BTreeSet<&str> =
            declared_roles.iter().map(|(_, r, _)| r.as_str()).collect();
        if unique_roles.len() == 1 {
            let r = (*unique_roles.iter().next().unwrap_or(&"")).to_owned();
            let pins: Vec<&str> = declared_roles.iter().map(|(_, _, p)| p.as_str()).collect();
            role_field = ProfileField::declared(r, format!("pin role ({})", pins.join(", ")));
        } else if unique_roles.len() == 2
            && unique_roles.contains("tx")
            && unique_roles.contains("rx")
        {
            let pins: Vec<&str> = declared_roles.iter().map(|(_, _, p)| p.as_str()).collect();
            role_field = ProfileField::declared(
                "tx_rx".to_owned(),
                format!("point-to-point tx/rx ({})", pins.join(", ")),
            );
        } else {
            let parts: Vec<String> = declared_roles
                .iter()
                .map(|(_, r, p)| format!("{p}={r}"))
                .collect();
            conflicts.push(format!(
                "Pins on net '{}' declare conflicting interface roles: {}",
                net.name,
                parts.join(", ")
            ));
            role_field = ProfileField::unknown("conflicting pin role declarations");
        }
    }

    // Soft Inferred fallback ONLY when no interface was declared and there is no conflict.
    if iface_field.basis == FieldBasis::Unknown && conflicts.is_empty() {
        if let Some(s) = suggestions
            .iter()
            .find(|s| s.positive == net.id || s.negative == net.id)
            && let Some(target) = &s.target
        {
            let id = catalog
                .and_then(|cat| cat.interface_by_target_name(&target.interface))
                .and_then(|entry| entry.id.clone())
                .unwrap_or_else(|| target.interface.clone());
            iface_field = ProfileField::inferred(
                id,
                format!("net name matches pair suggestion '{}' (hint only)", s.name),
            );
            if role_field.basis == FieldBasis::Unknown {
                let half = if s.positive == net.id { "dp" } else { "dn" };
                role_field = ProfileField::inferred(
                    half.to_owned(),
                    format!("polarity from pair suggestion '{}' (hint only)", s.name),
                );
            }
        } else if let Some((hint_iface, hint_role)) = infer_interface_from_name(&net.name) {
            iface_field = ProfileField::inferred(
                hint_iface.to_owned(),
                format!("net name '{}' hint only (unconfirmed)", net.name),
            );
            if role_field.basis == FieldBasis::Unknown
                && let Some(r) = hint_role
            {
                role_field = ProfileField::inferred(
                    r.to_owned(),
                    format!("net name '{}' hint only (unconfirmed)", net.name),
                );
            }
        }
    }

    (iface_field, role_field)
}

/// Conservative soft name hint for common buses. Strictly tagged `FieldBasis::Inferred`,
/// never used to drive a hard check or copper width (Decision 16).
fn infer_interface_from_name(name: &str) -> Option<(&'static str, Option<&'static str>)> {
    let upper = name.trim().to_ascii_uppercase();
    let tokens: Vec<&str> = upper
        .split(['_', '-', '.', '/'])
        .filter(|t| !t.is_empty())
        .collect();
    let has = |t: &str| tokens.contains(&t);

    if matches!(upper.as_str(), "USB_DP" | "USB_D+" | "USB2_DP" | "USB2_D+") {
        return Some(("usb2", Some("dp")));
    }
    if matches!(
        upper.as_str(),
        "USB_DM" | "USB_DN" | "USB_D-" | "USB2_DM" | "USB2_DN" | "USB2_D-"
    ) {
        return Some(("usb2", Some("dn")));
    }
    if upper == "SDA" || has("SDA") || (has("I2C") && has("SDA")) {
        return Some(("i2c", Some("sda")));
    }
    if upper == "SCL" || has("SCL") || (has("I2C") && has("SCL")) {
        return Some(("i2c", Some("scl")));
    }
    if has("MOSI") {
        return Some(("spi", Some("mosi")));
    }
    if has("MISO") {
        return Some(("spi", Some("miso")));
    }
    if has("SCLK") || (has("SPI") && has("SCK")) {
        return Some(("spi", Some("sck")));
    }
    if has("CANH") || (has("CAN") && has("H")) {
        return Some(("can", Some("canh")));
    }
    if has("CANL") || (has("CAN") && has("L")) {
        return Some(("can", Some("canl")));
    }
    if matches!(upper.as_str(), "UART_TX" | "TXD" | "U0TXD" | "U1TXD") {
        return Some(("uart", Some("tx")));
    }
    if matches!(upper.as_str(), "UART_RX" | "RXD" | "U0RXD" | "U1RXD") {
        return Some(("uart", Some("rx")));
    }
    None
}

fn resolve_voltage(
    net_override: Option<&crate::rules::ConfirmedElectrical>,
    class_def: Option<&crate::rules::NetClass>,
    class_elec: Option<&crate::rules::ConfirmedElectrical>,
    driver_voltages: &[(Option<i64>, Option<i64>, String)],
    all_voltages: &[(Option<i64>, Option<i64>, String)],
) -> (ProfileField<i64>, ProfileField<(i64, i64)>) {
    let mut range_field = ProfileField::unknown("");

    // Compute pin-declared range envelope if any pins declare min/max voltage.
    let bounds_source = if !driver_voltages.is_empty() {
        driver_voltages
    } else {
        all_voltages
    };
    let mut min_v: Option<i64> = None;
    let mut max_v: Option<i64> = None;
    let mut srcs: Vec<&str> = Vec::new();
    for (lo, hi, src) in bounds_source {
        if let Some(v) = *lo {
            min_v = Some(min_v.map_or(v, |cur| cur.max(v)));
        }
        if let Some(v) = *hi {
            max_v = Some(max_v.map_or(v, |cur| cur.min(v)));
        }
        srcs.push(src.as_str());
    }
    if let (Some(lo), Some(hi)) = (min_v, max_v)
        && lo <= hi
    {
        range_field = ProfileField::declared((lo, hi), srcs.join(", "));
    }

    if let Some(ov) = net_override
        && let Some(v) = ov.voltage_mv
    {
        return (ProfileField::declared(v, ov.source.clone()), range_field);
    }
    if let (Some(c), Some(ce)) = (class_def, class_elec)
        && let Some(v) = ce.voltage_mv
    {
        return (
            ProfileField::declared(v, format!("net class {} ({})", c.name, ce.source)),
            range_field,
        );
    }
    // Pin-declared nominal voltage: exact point (`min == max`) or driver `max_mv`.
    if let (Some(lo), Some(hi)) = (min_v, max_v) {
        if lo == hi {
            return (ProfileField::declared(lo, srcs.join(", ")), range_field);
        }
        if lo < hi {
            return (
                ProfileField::derived(
                    hi,
                    format!(
                        "upper bound of declared pin voltage range ({})",
                        srcs.join(", ")
                    ),
                ),
                range_field,
            );
        }
    } else if let Some(v) = max_v.or(min_v) {
        return (ProfileField::declared(v, srcs.join(", ")), range_field);
    }

    (ProfileField::unknown(""), range_field)
}

fn resolve_rate(
    net_override: Option<&crate::rules::ConfirmedElectrical>,
    class_def: Option<&crate::rules::NetClass>,
    class_elec: Option<&crate::rules::ConfirmedElectrical>,
    pin_rates: &[(u64, String)],
    declared_catalog: Option<CatalogSnapshot<'_>>,
) -> ProfileField<u64> {
    if let Some(ov) = net_override
        && let Some(r) = ov.max_rate_khz
    {
        return ProfileField::declared(r, ov.source.clone());
    }
    if let (Some(c), Some(ce)) = (class_def, class_elec)
        && let Some(r) = ce.max_rate_khz
    {
        return ProfileField::declared(r, format!("net class {} ({})", c.name, ce.source));
    }
    if let Some((rate, src)) = pin_rates.iter().max_by_key(|(r, _)| *r) {
        return ProfileField::declared(*rate, src.clone());
    }
    if let Some(entry) = declared_catalog
        && let Some(rate) = entry.max_rate_khz
    {
        return ProfileField::derived(rate, format!("interface catalog ({})", entry.display_name));
    }
    ProfileField::unknown("")
}

fn resolve_edge(
    net_override: Option<&crate::rules::ConfirmedElectrical>,
    class_def: Option<&crate::rules::NetClass>,
    class_elec: Option<&crate::rules::ConfirmedElectrical>,
    pin_edges: &[(u32, String)],
) -> ProfileField<u32> {
    if let Some(ov) = net_override
        && let Some(e) = ov.min_edge_ps
    {
        return ProfileField::declared(e, ov.source.clone());
    }
    if let (Some(c), Some(ce)) = (class_def, class_elec)
        && let Some(e) = ce.min_edge_ps
    {
        return ProfileField::declared(e, format!("net class {} ({})", c.name, ce.source));
    }
    // Fastest edge (smallest rise time) governs signal integrity.
    if let Some((edge, src)) = pin_edges.iter().min_by_key(|(e, _)| *e) {
        return ProfileField::declared(*edge, src.clone());
    }
    ProfileField::unknown("")
}

fn resolve_impedance(
    diff_pair: Option<&DiffPair>,
    class_def: Option<&crate::rules::NetClass>,
    declared_catalog: Option<CatalogSnapshot<'_>>,
) -> ProfileField<ImpedanceTarget> {
    if let Some(pair) = diff_pair
        && let Some(target) = &pair.target
    {
        return ProfileField::declared(
            ImpedanceTarget {
                single_ended_ohms: class_def.and_then(|c| c.signal.impedance),
                diff_ohms: Some(target.ohms),
                tolerance_pct: Some(target.tolerance_pct),
            },
            target.source.clone(),
        );
    }
    if let Some(c) = class_def
        && (c.signal.impedance.is_some() || c.signal.diff_impedance.is_some())
    {
        return ProfileField::declared(
            ImpedanceTarget {
                single_ended_ohms: c.signal.impedance,
                diff_ohms: c.signal.diff_impedance,
                tolerance_pct: c.signal.impedance_tolerance,
            },
            format!("net class {}", c.name),
        );
    }
    if let Some(entry) = declared_catalog
        && (entry.target.is_some() || entry.single_ended_ohms.is_some())
    {
        let src = entry
            .target
            .map(|t| format!("interface catalog: {}", t.source))
            .unwrap_or_else(|| format!("interface catalog ({})", entry.display_name));
        return ProfileField::derived(
            ImpedanceTarget {
                single_ended_ohms: entry.single_ended_ohms,
                diff_ohms: entry.target.map(|t| t.ohms),
                tolerance_pct: entry.target.map(|t| t.tolerance_pct),
            },
            src,
        );
    }
    ProfileField::unknown("")
}

fn resolve_max_length(
    project: &Project,
    net_id: Id,
    diff_pair: Option<&DiffPair>,
    declared_catalog: Option<CatalogSnapshot<'_>>,
) -> ProfileField<f64> {
    for group in &project.rules.length_groups {
        let in_group =
            group.nets.contains(&net_id) || diff_pair.is_some_and(|p| group.pairs.contains(&p.id));
        if in_group && let Some(target_nm) = group.target_nm {
            return ProfileField::declared(
                target_nm.to_mm_f64() + group.tolerance_nm.to_mm_f64(),
                format!("length group '{}'", group.name),
            );
        }
    }
    if let Some(entry) = declared_catalog
        && let Some(max_len) = entry.max_length_mm
    {
        return ProfileField::derived(
            max_len,
            format!("interface catalog ({})", entry.display_name),
        );
    }
    ProfileField::unknown("")
}

fn resolve_max_skew(
    class_def: Option<&crate::rules::NetClass>,
    declared_catalog: Option<CatalogSnapshot<'_>>,
) -> ProfileField<f64> {
    if let Some(c) = class_def
        && let Some(skew_nm) = c.signal.pair_max_skew_nm
    {
        return ProfileField::declared(skew_nm.to_mm_f64(), format!("net class {}", c.name));
    }
    if let Some(entry) = declared_catalog
        && let Some(skew) = entry.max_skew_mm
    {
        return ProfileField::derived(skew, format!("interface catalog ({})", entry.display_name));
    }
    ProfileField::unknown("")
}

fn resolve_max_vias(
    class_def: Option<&crate::rules::NetClass>,
    declared_catalog: Option<CatalogSnapshot<'_>>,
) -> ProfileField<u16> {
    if let Some(c) = class_def
        && let Some(max) = c.vias.as_ref().and_then(|v| v.max)
    {
        let clamped = u16::try_from(max).unwrap_or(u16::MAX);
        return ProfileField::declared(clamped, format!("net class {}", c.name));
    }
    if let Some(entry) = declared_catalog
        && let Some(vias) = entry.max_vias
    {
        return ProfileField::derived(vias, format!("interface catalog ({})", entry.display_name));
    }
    ProfileField::unknown("")
}

#[allow(clippy::too_many_arguments)]
fn resolve_role(
    net: &crate::model::Net,
    diff_pair: Option<&DiffPair>,
    declared_catalog: Option<CatalogSnapshot<'_>>,
    interface: &ProfileField<String>,
    interface_role: &ProfileField<String>,
    impedance_field: &ProfileField<ImpedanceTarget>,
    max_rate_khz: &ProfileField<u64>,
    min_edge_ps: &ProfileField<u32>,
    voltage_mv: &ProfileField<i64>,
    has_power_pin: bool,
    has_analog_pin: bool,
    has_digital_pin: bool,
    has_ground_port: bool,
    has_supply_port: bool,
    ties_on_net: &[NetTieLink],
    suggestions: &[PairSuggestion],
) -> ProfileField<NetRole> {
    if let Some(pair) = diff_pair {
        return ProfileField::declared(
            NetRole::DiffPair,
            format!("differential pair '{}'", pair.name),
        );
    }
    if interface.basis == FieldBasis::Declared {
        let is_diff_iface = declared_catalog.is_some_and(|e| e.target.is_some())
            || matches!(interface.value.as_deref(), Some("usb4" | "mipi_csi"));
        if is_diff_iface {
            return ProfileField::derived(
                NetRole::DiffPair,
                format!(
                    "declared differential interface '{}'",
                    interface.value.as_deref().unwrap_or("")
                ),
            );
        }
    }
    if ties_on_net
        .iter()
        .any(|t| t.purpose == TiePurpose::StarGround)
    {
        return ProfileField::declared(NetRole::Ground, "star-ground tie");
    }
    if has_ground_port {
        return ProfileField::declared(NetRole::Ground, "ground power port symbol");
    }
    if has_power_pin && voltage_mv.authoritative() == Some(&0) {
        return ProfileField::derived(NetRole::Ground, "0 mV power rail");
    }
    if has_supply_port {
        return ProfileField::declared(NetRole::Power, "supply power port symbol");
    }
    if has_power_pin {
        return ProfileField::derived(NetRole::Power, "active power pin(s)");
    }
    if interface_role.basis == FieldBasis::Declared
        && matches!(
            interface_role.value.as_deref(),
            Some("sck" | "scl" | "ref_clk" | "clk" | "clk_p" | "clk_n" | "clkp" | "clkn" | "mdc")
        )
    {
        return ProfileField::derived(
            NetRole::Clock,
            format!(
                "declared clock role '{}'",
                interface_role.value.as_deref().unwrap_or("")
            ),
        );
    }
    let has_auth_impedance = impedance_field
        .authoritative()
        .is_some_and(|z| z.single_ended_ohms.is_some() || z.diff_ohms.is_some());
    let fast_rate = max_rate_khz
        .authoritative()
        .is_some_and(|&r| r >= HIGH_SPEED_RATE_KHZ);
    let fast_edge = min_edge_ps
        .authoritative()
        .is_some_and(|&e| e <= HIGH_SPEED_EDGE_PS);
    if has_auth_impedance || fast_rate || fast_edge {
        return ProfileField::derived(
            NetRole::HighSpeed,
            if has_auth_impedance {
                "declared controlled impedance target"
            } else if fast_rate {
                "declared rate >= 10 MHz"
            } else {
                "declared edge time <= 2 ns"
            },
        );
    }
    if ties_on_net
        .iter()
        .any(|t| t.purpose == TiePurpose::KelvinSense)
    {
        return ProfileField::declared(NetRole::Analog, "Kelvin sense tie");
    }
    if has_analog_pin {
        return ProfileField::derived(NetRole::Analog, "active analog pin(s)");
    }
    if has_digital_pin {
        return ProfileField::derived(NetRole::Digital, "active digital pin(s)");
    }

    // Soft Inferred hints ONLY when no declared/derived signal kind or rule applies.
    if suggestions
        .iter()
        .any(|s| s.positive == net.id || s.negative == net.id)
    {
        return ProfileField::inferred(
            NetRole::DiffPair,
            "net name matches differential pair suggestion (hint only)",
        );
    }
    if interface.basis == FieldBasis::Inferred {
        let inferred_role = match interface.value.as_deref() {
            Some("usb2" | "usb3" | "usb4" | "lvds" | "hdmi" | "ethernet_mdi" | "mipi_csi") => {
                NetRole::DiffPair
            }
            _ => NetRole::Digital,
        };
        return ProfileField::inferred(
            inferred_role,
            format!("inferred from net name '{}' (hint only)", net.name),
        );
    }
    let upper = net.name.trim().to_ascii_uppercase();
    if matches!(upper.as_str(), "GND" | "AGND" | "DGND" | "PGND" | "VSS") {
        return ProfileField::inferred(
            NetRole::Ground,
            format!("net name '{}' suggests ground (hint only)", net.name),
        );
    }
    if upper.ends_with("CLK") || upper.starts_with("CLK_") || upper.starts_with("XTAL") {
        return ProfileField::inferred(
            NetRole::Clock,
            format!("net name '{}' suggests clock (hint only)", net.name),
        );
    }
    ProfileField::unknown("no active pin functions or rules declare a role")
}

fn resolve_current(
    net_override: Option<&crate::rules::ConfirmedElectrical>,
    class_def: Option<&crate::rules::NetClass>,
    class_elec: Option<&crate::rules::ConfirmedElectrical>,
    is_power_rail: bool,
    power_input_loads: &[(String, Option<u32>, String)],
    power_output_currents: &[(u32, String)],
    signal_currents: &[(u32, String)],
) -> ProfileField<u32> {
    if let Some(ov) = net_override
        && let Some(ua) = ov.current_max_ua
    {
        return ProfileField::declared(ua, ov.source.clone());
    }
    if let (Some(c), Some(ce)) = (class_def, class_elec)
        && let Some(ua) = ce.current_max_ua
    {
        return ProfileField::declared(ua, format!("net class {} ({})", c.name, ce.source));
    }
    if is_power_rail {
        if !power_input_loads.is_empty() {
            let missing = power_input_loads
                .iter()
                .filter(|(_, ua, _)| ua.is_none())
                .count();
            if missing == 0 {
                let total = power_input_loads
                    .iter()
                    .filter_map(|(_, ua, _)| *ua)
                    .fold(0u32, u32::saturating_add);
                let parts: Vec<String> = power_input_loads
                    .iter()
                    .filter_map(|(pin, ua, _)| ua.map(|v| format!("{pin}={v} uA")))
                    .collect();
                return ProfileField::derived(
                    total,
                    format!(
                        "derived sum of {} load(s) declared current_max_ua ({})",
                        power_input_loads.len(),
                        parts.join(" + ")
                    ),
                );
            }
            return ProfileField::unknown(format!(
                "{missing} of {} power load(s) missing declared current_max_ua",
                power_input_loads.len()
            ));
        }
        if let Some((ua, src)) = power_output_currents.iter().max_by_key(|(v, _)| *v) {
            return ProfileField::declared(*ua, src.clone());
        }
        return ProfileField::unknown("no load or source declares current_max_ua");
    }
    if let Some((ua, src)) = signal_currents.iter().max_by_key(|(v, _)| *v) {
        return ProfileField::declared(*ua, src.clone());
    }
    ProfileField::unknown("")
}

fn derive_net_layers(
    project: &Project,
    class_id: Option<NetClassId>,
    diff_pair: Option<&DiffPair>,
    impedance_field: &ProfileField<ImpedanceTarget>,
) -> Vec<DerivedLayerGeometry> {
    // Decision 16: NEVER derive copper widths from an Inferred or Unknown target.
    let Some(target) = impedance_field.authoritative() else {
        return Vec::new();
    };
    if target.single_ended_ohms.is_none() && target.diff_ohms.is_none() {
        return Vec::new();
    }
    let layers = project.stackup.layers();
    if let Some(pair) = diff_pair {
        return layers
            .into_iter()
            .map(|layer| DerivedLayerGeometry::from(impedance::derive_pair(project, pair, layer)))
            .collect();
    }
    if class_id
        .and_then(|c| project.rules.class(c))
        .is_some_and(|c| c.signal.impedance.is_some() || c.signal.diff_impedance.is_some())
    {
        return layers
            .into_iter()
            .map(|layer| DerivedLayerGeometry::from(impedance::derive(project, class_id, layer)))
            .collect();
    }
    Vec::new()
}

fn evaluate_pair(
    project: &Project,
    pair: &DiffPair,
    net_by_id: &BTreeMap<Id, &NetProfile>,
    catalog: Option<&crate::rules::signal::PairCatalog>,
    push_unknown: &mut impl FnMut(Option<Id>, Option<DiffPairId>, &str, &str, String),
) -> PairProfile {
    let pos = net_by_id.get(&pair.positive).copied();
    let neg = net_by_id.get(&pair.negative).copied();
    let positive_name = pos
        .map(|p| p.name.clone())
        .unwrap_or_else(|| format!("net {}", pair.positive));
    let negative_name = neg
        .map(|p| p.name.clone())
        .unwrap_or_else(|| format!("net {}", pair.negative));
    let class_id = project.rules.class_of(pair.positive, &positive_name);
    let class_def = class_id.and_then(|c| project.rules.class(c));

    // Interface for the pair: prefer declared on halves, else pair.target, else inferred hint.
    let interface = match (pos.map(|p| &p.interface), neg.map(|n| &n.interface)) {
        (Some(pi), Some(ni))
            if pi.basis == FieldBasis::Declared
                && (ni.basis != FieldBasis::Declared || pi.value == ni.value) =>
        {
            pi.clone()
        }
        (_, Some(ni)) if ni.basis == FieldBasis::Declared => ni.clone(),
        _ => {
            if let Some(t) = &pair.target {
                let id = catalog
                    .and_then(|cat| cat.interface_by_target_name(&t.interface))
                    .and_then(|e| e.id.clone())
                    .unwrap_or_else(|| t.interface.clone());
                ProfileField::declared(id, t.source.clone())
            } else if let Some(pi) = pos
                .map(|p| &p.interface)
                .filter(|p| p.basis == FieldBasis::Inferred)
            {
                pi.clone()
            } else if let Some(ni) = neg
                .map(|n| &n.interface)
                .filter(|n| n.basis == FieldBasis::Inferred)
            {
                ni.clone()
            } else {
                ProfileField::unknown("")
            }
        }
    };

    let declared_catalog = if interface.basis == FieldBasis::Declared {
        interface
            .value
            .as_deref()
            .and_then(|id| lookup_catalog(catalog, id))
    } else {
        None
    };

    // Differential impedance & tolerance: pair.target > class.signal > declared catalog.
    let (diff_impedance_ohms, tolerance_pct) = if let Some(target) = &pair.target {
        (
            ProfileField::declared(target.ohms, target.source.clone()),
            ProfileField::declared(target.tolerance_pct, target.source.clone()),
        )
    } else if let Some(c) = class_def
        && let Some(ohms) = c.signal.diff_impedance
    {
        let tol = match c.signal.impedance_tolerance {
            Some(t) => ProfileField::declared(t, format!("net class {}", c.name)),
            None => ProfileField::unknown(""),
        };
        (
            ProfileField::declared(ohms, format!("net class {}", c.name)),
            tol,
        )
    } else if let Some(entry) = declared_catalog
        && let Some(target) = entry.target
    {
        (
            ProfileField::derived(target.ohms, format!("interface catalog: {}", target.source)),
            ProfileField::derived(
                target.tolerance_pct,
                format!("interface catalog: {}", target.source),
            ),
        )
    } else {
        (ProfileField::unknown(""), ProfileField::unknown(""))
    };

    // Rate / length / skew / vias.
    let max_rate_khz = pick_higher_priority_u64(
        pos.map(|p| &p.max_rate_khz),
        neg.map(|n| &n.max_rate_khz),
        declared_catalog.and_then(|e| e.max_rate_khz.map(|r| (r, e.display_name))),
    );
    let max_length_mm =
        pick_authoritative_f64(pos.map(|p| &p.max_length_mm), neg.map(|n| &n.max_length_mm));
    let max_skew_mm = resolve_max_skew(class_def, declared_catalog);
    let max_vias = resolve_max_vias(class_def, declared_catalog);

    // Derive layer widths & gaps ONLY when differential impedance target is authoritative.
    let derived_layers = if let Some(&ohms) = diff_impedance_ohms.authoritative() {
        let mut effective_pair = pair.clone();
        if effective_pair.target.is_none()
            && class_def.is_none_or(|c| c.signal.diff_impedance.is_none())
            && let Some(target) = declared_catalog.and_then(|e| e.target.cloned())
        {
            effective_pair.target = Some(target);
        }
        // Only derive if the effective pair or class carries the impedance target.
        let has_target = effective_pair.target.is_some()
            || class_def.is_some_and(|c| c.signal.diff_impedance.is_some())
            || ohms > 0.0;
        if has_target {
            project
                .stackup
                .layers()
                .into_iter()
                .map(|layer| {
                    DerivedLayerGeometry::from(impedance::derive_pair(
                        project,
                        &effective_pair,
                        layer,
                    ))
                })
                .collect()
        } else {
            Vec::new()
        }
    } else {
        push_unknown(
            None,
            Some(pair.id),
            &pair.name,
            "diff_impedance_ohms",
            format!(
                "Differential pair '{}' has no declared or catalog differential impedance target",
                pair.name
            ),
        );
        Vec::new()
    };

    PairProfile {
        pair: pair.id,
        name: pair.name.clone(),
        positive: pair.positive,
        negative: pair.negative,
        positive_name,
        negative_name,
        class: class_id,
        interface,
        diff_impedance_ohms,
        tolerance_pct,
        max_rate_khz,
        max_length_mm,
        max_skew_mm,
        max_vias,
        derived_layers,
    }
}

fn pick_higher_priority_u64(
    a: Option<&ProfileField<u64>>,
    b: Option<&ProfileField<u64>>,
    catalog_fallback: Option<(u64, &str)>,
) -> ProfileField<u64> {
    for candidate in [a, b].into_iter().flatten() {
        if candidate.basis == FieldBasis::Declared {
            return candidate.clone();
        }
    }
    for candidate in [a, b].into_iter().flatten() {
        if candidate.basis == FieldBasis::Derived {
            return candidate.clone();
        }
    }
    if let Some((rate, label)) = catalog_fallback {
        return ProfileField::derived(rate, format!("interface catalog ({label})"));
    }
    ProfileField::unknown("")
}

fn pick_authoritative_f64(
    a: Option<&ProfileField<f64>>,
    b: Option<&ProfileField<f64>>,
) -> ProfileField<f64> {
    for candidate in [a, b].into_iter().flatten() {
        if candidate.basis.may_drive_check() {
            return candidate.clone();
        }
    }
    ProfileField::unknown("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{Error, Result};
    use crate::functions::{
        Function, PinElectrical, Resource, ResourceRole, Role, TerminalFunctions,
    };
    use crate::ids::{
        ComponentRef, DefinitionId, DefinitionKind, DefinitionRef, FunctionId, ResourceId,
        Revision, RoleId, SheetId, SymbolRef, UnitId,
    };
    use crate::library::pinout::{
        PinNumbers, PinoutAccept, PinoutClass, PinoutDevice, PinoutDocument, PinoutFunction,
        PinoutPeripheral, PinoutPin, PinoutReference, PinoutRole, PinoutTarget, PinoutVariant,
        stage as stage_pinout,
    };
    use crate::library::{
        ComponentDefinition, Decorations, Definition, DefinitionMeta, Drafts, Library, Pin,
        PinDirection, PinText, Published, Rotation, SymbolDefinition, Terminal, TerminalClass,
        Unit, publish_findings,
    };
    use crate::model::{ComponentInstance, Label, Net, Stackup, Wire, WireEnd};
    use crate::rules::signal::{DiffPairSpec, PairTarget};
    use crate::rules::{ConfirmedElectrical, NetClassSpec, ProjectRules, RulesCommand};
    use crate::units::PointNm;
    use std::collections::BTreeMap;

    fn req<'a, T>(opt: Option<&'a T>, what: &str) -> Result<&'a T> {
        opt.ok_or_else(|| Error::NotFound(what.to_owned()))
    }

    fn make_fn(
        id: u32,
        label: &str,
        direction: Direction,
        signal: SignalKind,
        drive: Drive,
        rr: Option<(u32, u32)>,
        electrical: Option<PinElectrical>,
    ) -> Function {
        Function {
            id: FunctionId(id),
            label: label.into(),
            direction,
            signal,
            drive,
            resource_role: rr.map(|(r, role)| ResourceRole {
                resource: ResourceId(r),
                role: RoleId(role),
            }),
            mux: None,
            mux_table: None,
            source: None,
            electrical,
            output_enable: None,
        }
    }

    fn publish_component(
        project: &mut Project,
        name: &str,
        prefix: &str,
        terminals: Vec<Terminal>,
        resources: Vec<Resource>,
    ) -> (ComponentRef, DefinitionId) {
        let comp_id = DefinitionId(project.allocate().unwrap_or(1));
        let sym_id = DefinitionId(project.allocate().unwrap_or(2));
        let pins: Vec<Pin> = terminals
            .iter()
            .enumerate()
            .map(|(i, t)| Pin {
                terminal: t.id,
                position: PointNm::from_mm_f64_rounded([0.0, (i as f64) * 2.54])
                    .unwrap_or_default(),
                direction: PinDirection::Right,
                length_nm: crate::units::Nm::from_mm_f64_rounded(2.54).unwrap_or_default(),
                decorations: Decorations::default(),
                name: PinText::default(),
                number: PinText::default(),
                added_by_import: false,
            })
            .collect();
        let symbol = SymbolDefinition {
            component: comp_id,
            next_local: 100,
            pin_text_height_nm: crate::library::graphics::PIN_TEXT_HEIGHT,
            units: vec![Unit {
                id: UnitId(1),
                label: "A".into(),
                graphics: Vec::new(),
                pins,
            }],
        };
        let comp = ComponentDefinition {
            next_local: 500,
            designator_prefix: prefix.into(),
            terminals,
            resources,
            representations: vec![SymbolRef::new(sym_id, Revision::FIRST)],
            ..ComponentDefinition::default()
        };
        project.library.symbols.push(Published {
            id: sym_id,
            revision: Revision::FIRST,
            meta: DefinitionMeta {
                name: format!("{name} symbol"),
                ..Default::default()
            },
            definition: symbol,
        });
        project.library.components.push(Published {
            id: comp_id,
            revision: Revision::FIRST,
            meta: DefinitionMeta {
                name: name.into(),
                ..Default::default()
            },
            definition: comp,
        });
        (ComponentRef::new(comp_id, Revision::FIRST), sym_id)
    }

    fn add_instance(
        project: &mut Project,
        designator: &str,
        component: ComponentRef,
        representation: DefinitionId,
    ) -> Id {
        let id = project.allocate().unwrap_or(1);
        project.instances.push(ComponentInstance {
            ties: BTreeMap::new(),
            id,
            component,
            designator: designator.into(),
            properties: BTreeMap::new(),
            representation,
            physical: None,
            unused_units: BTreeSet::new(),
            no_connect: BTreeSet::new(),
            functions: BTreeMap::new(),
            part: None,
            pin_config: BTreeMap::new(),
            marking: Default::default(),
            text_placements: BTreeMap::new(),
            board_only: false,
            population: Default::default(),
            bom_excluded: false,
            placement_excluded: false,
            companion_of: None,
            alternates: Vec::new(),
        });
        id
    }

    fn add_net(project: &mut Project, name: &str, endpoints: &[(Id, u32)]) -> Id {
        let id = project.next_net;
        project.next_net += 1;
        project.nets.push(Net {
            id,
            name: name.into(),
            terminals: endpoints
                .iter()
                .map(|&(instance, terminal)| Endpoint {
                    instance,
                    terminal: TerminalId(terminal),
                })
                .collect(),
        });
        id
    }

    fn add_power_port(project: &mut Project, name: &str, style: PowerStyle, ep: Endpoint) {
        let label_id = project.allocate().unwrap_or(1);
        let wire_id = project.allocate().unwrap_or(2);
        project.labels.push(Label {
            id: label_id,
            sheet: SheetId::FIRST,
            name: name.into(),
            kind: LabelKind::Power { style },
            position: PointNm::default(),
            rotation: Rotation::R0,
            manual: false,
            bus: None,
        });
        project.wires.push(Wire {
            id: wire_id,
            sheet: SheetId::FIRST,
            from: WireEnd::Terminal(ep),
            to: WireEnd::Label(crate::model::LabelRef { label: label_id }),
            corners: Vec::new(),
        });
    }

    #[test]
    fn existing_parts_and_files_load_unchanged() -> Result<()> {
        let ctx = standards::Context::fixture()?;
        let _scope = ctx.enter();

        // Pre-P1 Function, Resource, Role, NetClass, ProjectRules JSON without new fields.
        let old_fn: Function = serde_json::from_str(
            r#"{"id":1,"label":"gpio","direction":"input","signal":"digital","drive":"none","resource_role":null}"#,
        )?;
        assert!(old_fn.electrical.is_none());

        let old_res: Resource = serde_json::from_str(
            r#"{"id":10,"label":"UART0","roles":[{"id":11,"label":"tx","capacity":1,"required_when_used":false}]}"#,
        )?;
        assert!(old_res.interface.is_none());
        assert!(old_res.roles[0].interface_role.is_none());

        let old_rules: ProjectRules = serde_json::from_str(r#"{}"#)?;
        assert!(old_rules.net_profiles.is_empty());

        // Existing Engine::demo loads and profiles without error.
        let engine = crate::Engine::demo()?;
        let report = compute_net_profiles(engine.project());
        assert_eq!(report.nets.len(), engine.project().nets.len());
        Ok(())
    }

    #[test]
    fn declared_interface_and_electrical_pins_profile_without_name_matching() -> Result<()> {
        let ctx = standards::Context::fixture()?;
        let _scope = ctx.enter();

        let mut project = Project::default();
        let (comp_a, sym_a) = publish_component(
            &mut project,
            "Host",
            "U",
            vec![
                Terminal {
                    id: TerminalId(1),
                    name: "P1".into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            10,
                            "usb_dp",
                            Direction::Bidirectional,
                            SignalKind::Analog,
                            Drive::PushPull,
                            Some((20, 21)),
                            Some(PinElectrical {
                                voltage_min_mv: Some(0),
                                voltage_max_mv: Some(3600),
                                current_max_ua: None,
                                max_rate_khz: Some(480_000),
                                min_edge_ps: Some(500),
                                source: Some("Datasheet Table 4".into()),
                                ..Default::default()
                            }),
                        )],
                        design_default: None,
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
                Terminal {
                    id: TerminalId(2),
                    name: "P2".into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            11,
                            "usb_dn",
                            Direction::Bidirectional,
                            SignalKind::Analog,
                            Drive::PushPull,
                            Some((20, 22)),
                            None,
                        )],
                        design_default: None,
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
            ],
            vec![Resource {
                id: ResourceId(20),
                label: "USB0".into(),
                kind: Some("usb".into()),
                interface: Some("usb2".into()),
                roles: vec![
                    Role {
                        id: RoleId(21),
                        label: "dp".into(),
                        capacity: 1,
                        required_when_used: true,
                        signal: Some("D+".into()),
                        interface_role: Some("dp".into()),
                    },
                    Role {
                        id: RoleId(22),
                        label: "dn".into(),
                        capacity: 1,
                        required_when_used: true,
                        signal: Some("D-".into()),
                        interface_role: Some("dn".into()),
                    },
                ],
            }],
        );
        let u1 = add_instance(&mut project, "U1", comp_a, sym_a);
        // Opaque net names that carry ZERO name-matching signal.
        let n1 = add_net(&mut project, "OPAQUE_A", &[(u1, 1)]);
        let n2 = add_net(&mut project, "OPAQUE_B", &[(u1, 2)]);

        let report = compute_net_profiles(&project);
        let p1 = req(report.net(n1), "profile for OPAQUE_A")?;
        assert_eq!(p1.interface.value.as_deref(), Some("usb2"));
        assert_eq!(p1.interface.basis, FieldBasis::Declared);
        assert_eq!(p1.interface_role.value.as_deref(), Some("dp"));
        assert_eq!(p1.interface_role.basis, FieldBasis::Declared);
        assert_eq!(p1.role.value, Some(NetRole::DiffPair));
        assert_eq!(p1.role.basis, FieldBasis::Derived);
        assert_eq!(p1.max_rate_khz.value, Some(480_000));
        assert_eq!(p1.max_rate_khz.basis, FieldBasis::Declared);
        assert_eq!(p1.min_edge_ps.value, Some(500));
        assert_eq!(p1.min_edge_ps.basis, FieldBasis::Declared);
        assert_eq!(p1.impedance.basis, FieldBasis::Derived);
        assert_eq!(
            p1.impedance.value.as_ref().and_then(|z| z.diff_ohms),
            Some(90.0)
        );
        assert!(p1.conflicts.is_empty());

        let p2 = req(report.net(n2), "profile for OPAQUE_B")?;
        assert_eq!(p2.interface.value.as_deref(), Some("usb2"));
        assert_eq!(p2.interface.basis, FieldBasis::Declared);
        assert_eq!(p2.interface_role.value.as_deref(), Some("dn"));
        // Rate derived from catalog entry for usb2 even without pin-level rate.
        assert_eq!(p2.max_rate_khz.value, Some(480_000));
        assert_eq!(p2.max_rate_khz.basis, FieldBasis::Derived);
        Ok(())
    }

    #[test]
    fn derived_rail_current_sums_declared_loads_and_ignores_passives() -> Result<()> {
        let mut project = Project::default();
        let (ldo, ldo_sym) = publish_component(
            &mut project,
            "LDO",
            "U",
            vec![Terminal {
                id: TerminalId(1),
                name: "VOUT".into(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![make_fn(
                        10,
                        "vout",
                        Direction::PowerOutput,
                        SignalKind::Power,
                        Drive::None,
                        None,
                        Some(PinElectrical {
                            voltage_min_mv: Some(3300),
                            voltage_max_mv: Some(3300),
                            current_max_ua: Some(1_000_000),
                            max_rate_khz: None,
                            min_edge_ps: None,
                            source: Some("LDO DS p.3".into()),
                            ..Default::default()
                        }),
                    )],
                    design_default: None,
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            }],
            Vec::new(),
        );
        let (mcu, mcu_sym) = publish_component(
            &mut project,
            "MCU",
            "U",
            vec![Terminal {
                id: TerminalId(1),
                name: "VDD".into(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![make_fn(
                        10,
                        "vdd",
                        Direction::PowerInput,
                        SignalKind::Power,
                        Drive::None,
                        None,
                        Some(PinElectrical {
                            voltage_min_mv: Some(3000),
                            voltage_max_mv: Some(3600),
                            current_max_ua: Some(350_000),
                            max_rate_khz: None,
                            min_edge_ps: None,
                            source: Some("MCU DS Table 10".into()),
                            ..Default::default()
                        }),
                    )],
                    design_default: None,
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            }],
            Vec::new(),
        );
        let (sensor, sensor_sym) = publish_component(
            &mut project,
            "Sensor",
            "U",
            vec![Terminal {
                id: TerminalId(1),
                name: "VDD".into(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![make_fn(
                        10,
                        "vdd",
                        Direction::PowerInput,
                        SignalKind::Power,
                        Drive::None,
                        None,
                        Some(PinElectrical {
                            voltage_min_mv: Some(1800),
                            voltage_max_mv: Some(3600),
                            current_max_ua: Some(50_000),
                            max_rate_khz: None,
                            min_edge_ps: None,
                            source: Some("Sensor DS p.2".into()),
                            ..Default::default()
                        }),
                    )],
                    design_default: None,
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            }],
            Vec::new(),
        );
        let (cap, cap_sym) = publish_component(
            &mut project,
            "Cap",
            "C",
            vec![Terminal {
                id: TerminalId(1),
                name: "1".into(),
                class: TerminalClass::Electrical(TerminalFunctions::fixed(
                    FunctionId(10),
                    Direction::Passive,
                )),
                note: None,
            }],
            Vec::new(),
        );

        let u1 = add_instance(&mut project, "U1", ldo, ldo_sym);
        let u2 = add_instance(&mut project, "U2", mcu, mcu_sym);
        let u3 = add_instance(&mut project, "U3", sensor, sensor_sym);
        let c1 = add_instance(&mut project, "C1", cap, cap_sym);
        let rail = add_net(
            &mut project,
            "RAIL_A",
            &[(u1, 1), (u2, 1), (u3, 1), (c1, 1)],
        );

        let report = compute_net_profiles(&project);
        let p = req(report.net(rail), "rail profile")?;
        assert_eq!(p.role.value, Some(NetRole::Power));
        assert_eq!(p.voltage_mv.value, Some(3300));
        assert_eq!(p.voltage_mv.basis, FieldBasis::Declared);
        assert_eq!(p.current_max_ua.value, Some(400_000));
        assert_eq!(p.current_max_ua.basis, FieldBasis::Derived);
        assert!(p.current_max_ua.source.contains("sum of 2 load(s)"));
        assert_eq!(p.topology.sources.len(), 1);
        assert_eq!(p.topology.sinks.len(), 2);
        assert_eq!(p.topology.passives.len(), 1);
        assert!(report.unknowns_for_net(rail).is_empty());
        Ok(())
    }

    #[test]
    fn inferred_hints_stay_inferred_and_never_drive_widths_or_checks() -> Result<()> {
        let ctx = standards::Context::fixture()?;
        let _scope = ctx.enter();

        let mut project = Project {
            stackup: Stackup::preset(4)?,
            rules: crate::rules::fixtures::rules()?,
            ..Project::default()
        };
        let (part, sym) = publish_component(
            &mut project,
            "Header",
            "J",
            vec![
                Terminal {
                    id: TerminalId(1),
                    name: "1".into(),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(10),
                        Direction::Passive,
                    )),
                    note: None,
                },
                Terminal {
                    id: TerminalId(2),
                    name: "2".into(),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(11),
                        Direction::Passive,
                    )),
                    note: None,
                },
                Terminal {
                    id: TerminalId(3),
                    name: "3".into(),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(12),
                        Direction::Passive,
                    )),
                    note: None,
                },
                Terminal {
                    id: TerminalId(4),
                    name: "4".into(),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(13),
                        Direction::Passive,
                    )),
                    note: None,
                },
            ],
            Vec::new(),
        );
        let j1 = add_instance(&mut project, "J1", part, sym);
        let sda = add_net(&mut project, "SDA", &[(j1, 1)]);
        let scl = add_net(&mut project, "SCL", &[(j1, 2)]);
        let dp = add_net(&mut project, "USB_DP", &[(j1, 3)]);
        let dm = add_net(&mut project, "USB_DM", &[(j1, 4)]);

        let report = compute_net_profiles(&project);
        let p_sda = req(report.net(sda), "SDA")?;
        assert_eq!(p_sda.interface.value.as_deref(), Some("i2c"));
        assert_eq!(p_sda.interface.basis, FieldBasis::Inferred);
        assert!(!p_sda.interface.basis.may_drive_check());
        assert!(p_sda.interface.authoritative().is_none());

        let p_scl = req(report.net(scl), "SCL")?;
        assert_eq!(p_scl.interface.value.as_deref(), Some("i2c"));
        assert_eq!(p_scl.interface.basis, FieldBasis::Inferred);

        let p_dp = req(report.net(dp), "USB_DP")?;
        assert_eq!(p_dp.interface.value.as_deref(), Some("usb2"));
        assert_eq!(p_dp.interface.basis, FieldBasis::Inferred);
        // Strictly NEVER promoted to Declared, NEVER derives impedance or layer widths!
        assert_eq!(p_dp.impedance.basis, FieldBasis::Unknown);
        assert!(p_dp.derived_layers.is_empty());

        let p_dm = req(report.net(dm), "USB_DM")?;
        assert_eq!(p_dm.interface.basis, FieldBasis::Inferred);
        assert!(p_dm.derived_layers.is_empty());
        Ok(())
    }

    #[test]
    fn esp32_devboard_fixture_profiles_usb_pair_and_power_rails_with_deduped_unknowns() -> Result<()>
    {
        let ctx = standards::Context::fixture()?;
        let _scope = ctx.enter();

        let mut project = Project {
            stackup: Stackup::preset(4)?,
            rules: crate::rules::fixtures::rules()?,
            ..Project::default()
        };

        // USB-C connector: VBUS (PowerOutput 5V), GND (PowerInput), D+/D- (usb2).
        let (usbc, usbc_sym) = publish_component(
            &mut project,
            "USB-C",
            "J",
            vec![
                Terminal {
                    id: TerminalId(1),
                    name: "VBUS".into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            10,
                            "vbus",
                            Direction::PowerOutput,
                            SignalKind::Power,
                            Drive::None,
                            None,
                            Some(PinElectrical {
                                voltage_min_mv: Some(5000),
                                voltage_max_mv: Some(5000),
                                current_max_ua: Some(1_500_000),
                                max_rate_khz: None,
                                min_edge_ps: None,
                                source: Some("USB-C spec".into()),
                                ..Default::default()
                            }),
                        )],
                        design_default: None,
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
                Terminal {
                    id: TerminalId(2),
                    name: "GND".into(),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(11),
                        Direction::PowerInput,
                    )),
                    note: None,
                },
                Terminal {
                    id: TerminalId(3),
                    name: "D+".into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            12,
                            "dp",
                            Direction::Bidirectional,
                            SignalKind::Analog,
                            Drive::PushPull,
                            Some((20, 21)),
                            None,
                        )],
                        design_default: None,
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
                Terminal {
                    id: TerminalId(4),
                    name: "D-".into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            13,
                            "dn",
                            Direction::Bidirectional,
                            SignalKind::Analog,
                            Drive::PushPull,
                            Some((20, 22)),
                            None,
                        )],
                        design_default: None,
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
            ],
            vec![Resource {
                id: ResourceId(20),
                label: "USB".into(),
                kind: Some("usb".into()),
                interface: Some("usb2".into()),
                roles: vec![
                    Role {
                        id: RoleId(21),
                        label: "dp".into(),
                        capacity: 1,
                        required_when_used: true,
                        signal: Some("D+".into()),
                        interface_role: Some("dp".into()),
                    },
                    Role {
                        id: RoleId(22),
                        label: "dn".into(),
                        capacity: 1,
                        required_when_used: true,
                        signal: Some("D-".into()),
                        interface_role: Some("dn".into()),
                    },
                ],
            }],
        );

        // LDO 5V -> 3V3 (VIN missing current_max_ua to exercise rail unknown deduplication).
        let (ldo, ldo_sym) = publish_component(
            &mut project,
            "TLV75733",
            "U",
            vec![
                Terminal {
                    id: TerminalId(1),
                    name: "VIN".into(),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(10),
                        Direction::PowerInput,
                    )),
                    note: None,
                },
                Terminal {
                    id: TerminalId(2),
                    name: "VOUT".into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            11,
                            "vout",
                            Direction::PowerOutput,
                            SignalKind::Power,
                            Drive::None,
                            None,
                            Some(PinElectrical {
                                voltage_min_mv: Some(3300),
                                voltage_max_mv: Some(3300),
                                current_max_ua: Some(1_000_000),
                                max_rate_khz: None,
                                min_edge_ps: None,
                                source: Some("TLV757P DS Table 6.5".into()),
                                ..Default::default()
                            }),
                        )],
                        design_default: None,
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
                Terminal {
                    id: TerminalId(3),
                    name: "GND".into(),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(12),
                        Direction::PowerInput,
                    )),
                    note: None,
                },
            ],
            Vec::new(),
        );

        // ESP32-S3 module: 3V3 (500 mA), GND, USB D+/D-.
        let (esp32, esp32_sym) = publish_component(
            &mut project,
            "ESP32-S3",
            "U",
            vec![
                Terminal {
                    id: TerminalId(1),
                    name: "3V3".into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            10,
                            "3v3",
                            Direction::PowerInput,
                            SignalKind::Power,
                            Drive::None,
                            None,
                            Some(PinElectrical {
                                voltage_min_mv: Some(3000),
                                voltage_max_mv: Some(3600),
                                current_max_ua: Some(500_000),
                                max_rate_khz: None,
                                min_edge_ps: None,
                                source: Some("ESP32-S3 DS §4.2".into()),
                                ..Default::default()
                            }),
                        )],
                        design_default: None,
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
                Terminal {
                    id: TerminalId(2),
                    name: "GND".into(),
                    class: TerminalClass::Electrical(TerminalFunctions::fixed(
                        FunctionId(11),
                        Direction::PowerInput,
                    )),
                    note: None,
                },
                Terminal {
                    id: TerminalId(3),
                    name: "IO20".into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            12,
                            "usb_dp",
                            Direction::Bidirectional,
                            SignalKind::Analog,
                            Drive::PushPull,
                            Some((20, 21)),
                            None,
                        )],
                        design_default: None,
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
                Terminal {
                    id: TerminalId(4),
                    name: "IO19".into(),
                    class: TerminalClass::Electrical(TerminalFunctions {
                        functions: vec![make_fn(
                            13,
                            "usb_dn",
                            Direction::Bidirectional,
                            SignalKind::Analog,
                            Drive::PushPull,
                            Some((20, 22)),
                            None,
                        )],
                        design_default: None,
                        gpio: None,
                        options: Vec::new(),
                    }),
                    note: None,
                },
            ],
            vec![Resource {
                id: ResourceId(20),
                label: "USB_SERIAL_JTAG".into(),
                kind: Some("usb".into()),
                interface: Some("usb2".into()),
                roles: vec![
                    Role {
                        id: RoleId(21),
                        label: "dp".into(),
                        capacity: 1,
                        required_when_used: true,
                        signal: Some("USB_D+".into()),
                        interface_role: Some("dp".into()),
                    },
                    Role {
                        id: RoleId(22),
                        label: "dn".into(),
                        capacity: 1,
                        required_when_used: true,
                        signal: Some("USB_D-".into()),
                        interface_role: Some("dn".into()),
                    },
                ],
            }],
        );

        let j1 = add_instance(&mut project, "J1", usbc, usbc_sym);
        let u1 = add_instance(&mut project, "U1", ldo, ldo_sym);
        let u2 = add_instance(&mut project, "U2", esp32, esp32_sym);

        let vbus = add_net(&mut project, "VBUS", &[(j1, 1), (u1, 1)]);
        let v3v3 = add_net(&mut project, "3V3", &[(u1, 2), (u2, 1)]);
        let gnd = add_net(&mut project, "GND", &[(j1, 2), (u1, 3), (u2, 2)]);
        let usb_dp = add_net(&mut project, "USB_D+", &[(j1, 3), (u2, 3)]);
        let usb_dn = add_net(&mut project, "USB_D-", &[(j1, 4), (u2, 4)]);

        add_power_port(
            &mut project,
            "GND",
            PowerStyle::Ground,
            Endpoint {
                instance: j1,
                terminal: TerminalId(2),
            },
        );
        add_power_port(
            &mut project,
            "3V3",
            PowerStyle::Bar,
            Endpoint {
                instance: u1,
                terminal: TerminalId(2),
            },
        );

        let usb_target = PairTarget {
            interface: "USB 2.0 High-Speed".into(),
            ohms: 90.0,
            tolerance_pct: 15.0,
            source: "TI SLLU149E §5.3".into(),
            url: "https://www.ti.com/lit/ug/sllu149e/sllu149e.pdf#page=19".into(),
        };
        let added = crate::rules::apply_added(
            &mut project.rules,
            RulesCommand::AddDiffPair {
                pair: DiffPairSpec {
                    name: "USB_D".into(),
                    positive: usb_dp,
                    negative: usb_dn,
                    target: Some(usb_target),
                },
            },
        )?;
        let Some(crate::rules::signal::Added::Pair(pair_id)) = added else {
            return Err(Error::Invalid("expected DiffPairId".into()));
        };

        let report = compute_net_profiles(&project);

        // USB pair profiled cleanly with stackup-derived width and gap on outer layers.
        let pair_prof = req(report.pair(pair_id), "USB_D pair profile")?;
        assert_eq!(pair_prof.interface.value.as_deref(), Some("usb2"));
        assert_eq!(pair_prof.interface.basis, FieldBasis::Declared);
        assert_eq!(pair_prof.diff_impedance_ohms.value, Some(90.0));
        assert_eq!(pair_prof.diff_impedance_ohms.basis, FieldBasis::Declared);
        assert!(!pair_prof.derived_layers.is_empty());
        assert!(
            pair_prof
                .derived_layers
                .iter()
                .any(|l| l.pair_width_mm.is_some() && l.pair_gap_mm.is_some()),
            "expected derived pair width and gap from 4L stackup: {:?}",
            pair_prof.derived_layers
        );

        // 3V3 rail: source U1.VOUT, sink U2.3V3, 3300 mV declared, 500 mA derived.
        let p_3v3 = req(report.net(v3v3), "3V3")?;
        assert_eq!(p_3v3.role.value, Some(NetRole::Power));
        assert_eq!(p_3v3.voltage_mv.value, Some(3300));
        assert_eq!(p_3v3.current_max_ua.value, Some(500_000));
        assert_eq!(p_3v3.current_max_ua.basis, FieldBasis::Derived);
        assert_eq!(p_3v3.topology.sources.len(), 1);
        assert_eq!(p_3v3.topology.sinks.len(), 1);
        assert!(report.unknowns_for_net(v3v3).is_empty());

        // GND net: declared Ground via PowerStyle::Ground, no current unknown.
        let p_gnd = req(report.net(gnd), "GND")?;
        assert_eq!(p_gnd.role.value, Some(NetRole::Ground));
        assert_eq!(p_gnd.role.basis, FieldBasis::Declared);
        assert!(report.unknowns_for_net(gnd).is_empty());

        // VBUS rail: U1.VIN lacks current_max_ua -> listed ONCE in unknowns.
        let p_vbus = req(report.net(vbus), "VBUS")?;
        assert_eq!(p_vbus.role.value, Some(NetRole::Power));
        assert_eq!(p_vbus.voltage_mv.value, Some(5000));
        assert_eq!(p_vbus.current_max_ua.basis, FieldBasis::Unknown);
        let vbus_unknowns = report.unknowns_for_net(vbus);
        assert_eq!(vbus_unknowns.len(), 1);
        assert_eq!(vbus_unknowns[0].field, "current_max_ua");

        // Confirm VBUS current via RulesCommand::SetNetProfile -> becomes Declared and clears unknown!
        crate::rules::apply(
            &mut project.rules,
            RulesCommand::SetNetProfile {
                net: vbus,
                profile: Some(ConfirmedElectrical {
                    voltage_mv: Some(5000),
                    current_max_ua: Some(600_000),
                    max_rate_khz: None,
                    min_edge_ps: None,
                    interface: None,
                    role: None,
                    signal_class: None,
                    source: "set by the person".into(),
                }),
            },
        )?;
        // Round-trip ProjectRules through JSON to verify persistence.
        let json = serde_json::to_string(&project.rules)?;
        let reloaded: ProjectRules = serde_json::from_str(&json)?;
        assert_eq!(reloaded, project.rules);

        let report_after = compute_net_profiles(&project);
        let p_vbus_after = req(report_after.net(vbus), "VBUS after confirm")?;
        assert_eq!(p_vbus_after.current_max_ua.value, Some(600_000));
        assert_eq!(p_vbus_after.current_max_ua.basis, FieldBasis::Declared);
        assert_eq!(p_vbus_after.current_max_ua.source, "set by the person");
        assert!(report_after.unknowns_for_net(vbus).is_empty());
        Ok(())
    }

    #[test]
    fn net_class_electrical_and_per_net_override_precedence() -> Result<()> {
        let mut project = Project::default();
        let (part, sym) = publish_component(
            &mut project,
            "Pin",
            "J",
            vec![Terminal {
                id: TerminalId(1),
                name: "1".into(),
                class: TerminalClass::Electrical(TerminalFunctions::fixed(
                    FunctionId(10),
                    Direction::PowerInput,
                )),
                note: None,
            }],
            Vec::new(),
        );
        let j1 = add_instance(&mut project, "J1", part, sym);
        let rail = add_net(&mut project, "HV_48V", &[(j1, 1)]);

        let class_id = crate::rules::apply(
            &mut project.rules,
            RulesCommand::AddNetClass {
                class: NetClassSpec {
                    name: "HighVoltage".into(),
                    electrical: Some(ConfirmedElectrical {
                        voltage_mv: Some(48_000),
                        current_max_ua: Some(5_000_000),
                        max_rate_khz: None,
                        min_edge_ps: None,
                        interface: None,
                        role: None,
                        signal_class: None,
                        source: "Board spec §2".into(),
                    }),
                    ..Default::default()
                },
            },
        )?
        .ok_or_else(|| Error::Invalid("expected NetClassId".into()))?;
        crate::rules::apply(
            &mut project.rules,
            RulesCommand::AssignNets {
                nets: vec![rail],
                class: Some(class_id),
            },
        )?;

        let r1 = compute_net_profiles(&project);
        let p1 = req(r1.net(rail), "HV_48V")?;
        assert_eq!(p1.voltage_mv.value, Some(48_000));
        assert_eq!(p1.voltage_mv.basis, FieldBasis::Declared);
        assert_eq!(p1.current_max_ua.value, Some(5_000_000));
        assert_eq!(p1.current_max_ua.basis, FieldBasis::Declared);
        assert!(r1.unknowns_for_net(rail).is_empty());

        // Per-net confirmed override wins over class electrical.
        crate::rules::apply(
            &mut project.rules,
            RulesCommand::SetNetProfile {
                net: rail,
                profile: Some(ConfirmedElectrical {
                    voltage_mv: None,
                    current_max_ua: Some(3_000_000),
                    max_rate_khz: None,
                    min_edge_ps: None,
                    interface: None,
                    role: None,
                    signal_class: None,
                    source: "confirmed in review".into(),
                }),
            },
        )?;
        let r2 = compute_net_profiles(&project);
        let p2 = req(r2.net(rail), "HV_48V override")?;
        assert_eq!(p2.voltage_mv.value, Some(48_000)); // still from class
        assert_eq!(p2.current_max_ua.value, Some(3_000_000)); // overridden per-net
        assert_eq!(p2.current_max_ua.source, "confirmed in review");
        Ok(())
    }

    #[test]
    fn publish_validates_resource_interface_and_role_against_catalog() -> Result<()> {
        let ctx = standards::Context::fixture()?;
        let _scope = ctx.enter();

        let mut project = Project::default();
        let (bad_comp, _) = publish_component(
            &mut project,
            "BadIface",
            "U",
            vec![Terminal {
                id: TerminalId(1),
                name: "P1".into(),
                class: TerminalClass::Electrical(TerminalFunctions::fixed(
                    FunctionId(10),
                    Direction::Passive,
                )),
                note: None,
            }],
            vec![
                Resource {
                    id: ResourceId(20),
                    label: "BOGUS".into(),
                    kind: None,
                    interface: Some("no_such_bus".into()),
                    roles: vec![Role {
                        id: RoleId(21),
                        label: "x".into(),
                        capacity: 1,
                        required_when_used: false,
                        signal: None,
                        interface_role: None,
                    }],
                },
                Resource {
                    id: ResourceId(30),
                    label: "USB0".into(),
                    kind: None,
                    interface: Some("usb2".into()),
                    roles: vec![Role {
                        id: RoleId(31),
                        label: "bad".into(),
                        capacity: 1,
                        required_when_used: false,
                        signal: None,
                        interface_role: Some("not_a_usb_role".into()),
                    }],
                },
            ],
        );

        let findings = publish_findings(
            &project.library,
            DefinitionRef {
                kind: DefinitionKind::Component,
                id: bad_comp.id,
                revision: bad_comp.revision,
            },
        );
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("unknown interface")
                    && f.message.contains("no_such_bus")),
            "{findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("not_a_usb_role") && f.message.contains("usb2")),
            "{findings:?}"
        );
        Ok(())
    }

    #[test]
    fn pinout_import_stages_optional_electrical_and_interface_columns() -> Result<()> {
        let ctx = standards::Context::fixture()?;
        let _scope = ctx.enter();

        let doc = PinoutDocument {
            format: 1,
            device: PinoutDevice {
                name: "SensorIC".into(),
                reference: PinoutReference {
                    title: "SensorIC Datasheet".into(),
                    document_revision: Some("Rev A".into()),
                    url: None,
                },
            },
            variants: vec![PinoutVariant {
                name: "QFN-8".into(),
                package_row: None,
                terminal_count: 2,
            }],
            peripherals: vec![PinoutPeripheral {
                label: "I2C0".into(),
                kind: Some("i2c".into()),
                interface: Some("i2c".into()),
                roles: vec![PinoutRole {
                    label: "sda".into(),
                    signal: Some("SDA".into()),
                    capacity: 1,
                    required_when_used: false,
                    interface_role: Some("sda".into()),
                }],
            }],
            pins: vec![
                PinoutPin {
                    row: "r1".into(),
                    number: BTreeMap::from([("QFN-8".into(), PinNumbers::from("1"))]),
                    name: "VDD".into(),
                    class: PinoutClass::Electrical,
                    gpio: None,
                    options: Default::default(),
                    polarity: None,
                    clock_edge: None,
                    functions: vec![PinoutFunction {
                        label: "vdd".into(),
                        direction: Direction::PowerInput,
                        signal: SignalKind::Power,
                        drive: Drive::None,
                        output_enable: None,
                        peripheral: None,
                        role: None,
                        mux: None,
                        mux_table: None,
                        voltage_min_mv: Some(1800),
                        voltage_max_mv: Some(3600),
                        current_max_ua: Some(12_000),
                        current_kind: None,
                        max_rate_khz: None,
                        min_edge_ps: None,
                        electrical_source: None,
                        electrical_conditions: Vec::new(),
                        electrical_facts: Vec::new(),
                    }],
                    default: None,
                    source: Some(crate::functions::SourceSpan {
                        page: Some(5),
                        table: Some("Table 2".into()),
                    }),
                    uncertain: false,
                    note: None,
                },
                PinoutPin {
                    row: "r2".into(),
                    number: BTreeMap::from([("QFN-8".into(), PinNumbers::from("2"))]),
                    name: "SDA".into(),
                    class: PinoutClass::Electrical,
                    gpio: None,
                    options: Default::default(),
                    polarity: None,
                    clock_edge: None,
                    functions: vec![PinoutFunction {
                        label: "i2c_sda".into(),
                        direction: Direction::Bidirectional,
                        signal: SignalKind::Digital,
                        drive: Drive::OpenDrain,
                        output_enable: None,
                        peripheral: Some("I2C0".into()),
                        role: Some("sda".into()),
                        mux: None,
                        mux_table: None,
                        voltage_min_mv: None,
                        voltage_max_mv: None,
                        current_max_ua: None,
                        current_kind: None,
                        max_rate_khz: Some(400),
                        min_edge_ps: None,
                        electrical_source: None,
                        electrical_conditions: Vec::new(),
                        electrical_facts: Vec::new(),
                    }],
                    default: None,
                    source: None,
                    uncertain: false,
                    note: None,
                },
            ],
            rules: Vec::new(),
        };

        let mut next_id = 100u64;
        let staged = stage_pinout(
            &Library::default(),
            &Drafts::default(),
            &PinoutTarget::New {
                name: "SensorIC".into(),
                row: None,
            },
            &doc,
            &PinoutAccept::All,
            &mut || {
                next_id += 1;
                Ok(DefinitionId(next_id))
            },
        )?;
        let Definition::Component(comp) = &staged.drafts[0].definition else {
            return Err(Error::Invalid("expected component draft".into()));
        };
        assert_eq!(comp.resources[0].interface.as_deref(), Some("i2c"));
        assert_eq!(
            comp.resources[0].roles[0].interface_role.as_deref(),
            Some("sda")
        );
        let vdd_elec = req(
            comp.terminals[0]
                .functions()
                .and_then(|tf| tf.functions[0].electrical.as_ref()),
            "staged VDD PinElectrical",
        )?;
        assert_eq!(vdd_elec.voltage_min_mv, Some(1800));
        assert_eq!(vdd_elec.voltage_max_mv, Some(3600));
        assert_eq!(vdd_elec.current_max_ua, Some(12_000));
        assert!(
            vdd_elec
                .source
                .as_deref()
                .is_some_and(|s| s.contains("Table 2") && s.contains("p. 5"))
        );
        let sda_elec = req(
            comp.terminals[1]
                .functions()
                .and_then(|tf| tf.functions[0].electrical.as_ref()),
            "staged SDA PinElectrical",
        )?;
        assert_eq!(sda_elec.max_rate_khz, Some(400));
        Ok(())
    }

    #[test]
    fn conflicting_pin_interfaces_are_reported_as_conflict_not_resolved() -> Result<()> {
        let ctx = standards::Context::fixture()?;
        let _scope = ctx.enter();

        let mut project = Project::default();
        let (comp_a, sym_a) = publish_component(
            &mut project,
            "A",
            "U",
            vec![Terminal {
                id: TerminalId(1),
                name: "P1".into(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![make_fn(
                        10,
                        "sda",
                        Direction::Bidirectional,
                        SignalKind::Digital,
                        Drive::OpenDrain,
                        Some((20, 21)),
                        None,
                    )],
                    design_default: None,
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            }],
            vec![Resource {
                id: ResourceId(20),
                label: "I2C0".into(),
                kind: Some("i2c".into()),
                interface: Some("i2c".into()),
                roles: vec![Role {
                    id: RoleId(21),
                    label: "sda".into(),
                    capacity: 1,
                    required_when_used: false,
                    signal: Some("SDA".into()),
                    interface_role: Some("sda".into()),
                }],
            }],
        );
        let (comp_b, sym_b) = publish_component(
            &mut project,
            "B",
            "U",
            vec![Terminal {
                id: TerminalId(1),
                name: "P1".into(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![make_fn(
                        10,
                        "mosi",
                        Direction::Output,
                        SignalKind::Digital,
                        Drive::PushPull,
                        Some((20, 21)),
                        None,
                    )],
                    design_default: None,
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            }],
            vec![Resource {
                id: ResourceId(20),
                label: "SPI0".into(),
                kind: Some("spi".into()),
                interface: Some("spi".into()),
                roles: vec![Role {
                    id: RoleId(21),
                    label: "mosi".into(),
                    capacity: 1,
                    required_when_used: false,
                    signal: Some("MOSI".into()),
                    interface_role: Some("mosi".into()),
                }],
            }],
        );

        let u1 = add_instance(&mut project, "U1", comp_a, sym_a);
        let u2 = add_instance(&mut project, "U2", comp_b, sym_b);
        let net = add_net(&mut project, "MISMATCH", &[(u1, 1), (u2, 1)]);

        let report = compute_net_profiles(&project);
        let p = req(report.net(net), "MISMATCH")?;
        assert_eq!(p.interface.basis, FieldBasis::Unknown);
        assert_eq!(p.conflicts.len(), 1);
        assert!(p.conflicts[0].contains("conflicting interfaces"));
        Ok(())
    }
}
