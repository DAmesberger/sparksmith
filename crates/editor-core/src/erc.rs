//! Net-level electrical rules over active terminal behavior. Each terminal's
//! behavior is its active function from `instances::function_resolution`;
//! an unresolved terminal is reported and excluded from the drive rules, so
//! ERC never assumes all alternatives at once and never picks one.
//!
//! Findings describe circuit state and never block a component stage. A
//! terminal alone on its net is not an ERC condition: completeness reports it
//! once as `instance.terminal_unaccounted`. Pin rule `warn` verdicts are ERC
//! notes (`config.rule_note`); `require` verdicts and rule failures block
//! electrical resolution and are completeness findings.
use crate::diagnostics::FindingCode;
use crate::diagnostics::{Finding, ObjectRef};
use crate::functions::{ActiveFunction, Direction, Drive, EnablePolarity, Resolution};
use crate::ids::{Endpoint, FunctionId, Id};
use crate::instances;
use crate::model::{ComponentInstance, Net, Project};
use std::collections::{BTreeMap, BTreeSet};

mod labels;

/// What one net terminal contributes to the net rules.
enum Behavior<'a> {
    Active(&'a ActiveFunction),
    Unresolved,
}

/// A terminal for a message: "R1 terminal ‘VCC’", by designator and the
/// terminal's name in the instance's component revision.
fn terminal(project: &Project, endpoint: Endpoint) -> String {
    let Some(instance) = project.instance(endpoint.instance) else {
        return format!("terminal {}", endpoint.terminal);
    };
    let name = project
        .library
        .component(instance.component)
        .and_then(|c| c.definition.terminal(endpoint.terminal))
        .map_or_else(
            || endpoint.terminal.to_string(),
            |t| format!("‘{}’", t.name),
        );
    format!("{} terminal {name}", instance.designator)
}

fn behavior<'a>(
    resolutions: &'a BTreeMap<Id, Resolution>,
    endpoint: Endpoint,
) -> Option<Behavior<'a>> {
    let resolution = resolutions.get(&endpoint.instance)?;
    if let Some(active) = resolution.active(endpoint.terminal) {
        return Some(Behavior::Active(active));
    }
    resolution
        .unresolved
        .contains(&endpoint.terminal)
        .then_some(Behavior::Unresolved)
}

/// A terminal's quoted name in its instance's component revision, or its
/// terminal number when unavailable.
fn terminal_short_name(project: &Project, endpoint: Endpoint) -> String {
    project
        .instance(endpoint.instance)
        .and_then(|instance| project.library.component(instance.component))
        .and_then(|c| c.definition.terminal(endpoint.terminal))
        .map_or_else(
            || endpoint.terminal.to_string(),
            |t| format!("‘{}’", t.name),
        )
}

/// Static logic level of a power rail for output-enable strapping analysis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RailLevel {
    Low,
    High,
}

/// How an output-enable control terminal's net is driven.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlState {
    /// Unconnected or connected only to inputs/undriven power inputs with no rail.
    Floating,
    /// Statically strapped to a low (GND/0V) or high (positive supply) rail.
    Rail(RailLevel),
    /// Dynamically driven by a logic output/bidirectional pin or passive pull/header.
    Dynamic,
}

struct ControlContext {
    states: BTreeMap<Endpoint, ControlState>,
    grounded_nets: BTreeSet<Id>,
}

impl ControlContext {
    fn state(&self, endpoint: Endpoint) -> ControlState {
        self.states
            .get(&endpoint)
            .copied()
            .unwrap_or(ControlState::Floating)
    }
}

fn is_ground_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "GND" | "AGND" | "DGND" | "PGND" | "GNDA" | "GNDD" | "VSS" | "AVSS" | "DVSS" | "0V"
    )
}

fn power_output_level(
    project: &Project,
    endpoint: Endpoint,
    function_id: FunctionId,
    net_name: &str,
) -> RailLevel {
    if let Some(instance) = project.instance(endpoint.instance)
        && let Some(component) = project.library.component(instance.component)
        && let Some(term) = component.definition.terminal(endpoint.terminal)
    {
        if let Some(elec) = term
            .functions()
            .and_then(|tf| tf.function(function_id))
            .and_then(|f| f.electrical.as_ref())
        {
            if elec.voltage_min_mv.is_some_and(|v| v > 0)
                || elec.voltage_max_mv.is_some_and(|v| v > 0)
            {
                return RailLevel::High;
            }
            if elec.voltage_max_mv == Some(0) && elec.voltage_min_mv.is_none_or(|v| v == 0) {
                return RailLevel::Low;
            }
        }
        if is_ground_name(&term.name) {
            return RailLevel::Low;
        }
    }
    if is_ground_name(net_name) {
        RailLevel::Low
    } else {
        RailLevel::High
    }
}

fn classify_control_net(
    project: &Project,
    net: &Net,
    member_ids: &[Id],
    resolutions: &BTreeMap<Id, Resolution>,
    grounded: &BTreeSet<Id>,
    supply_ports: &BTreeSet<Id>,
) -> ControlState {
    let mut has_logic_driver = false;
    let mut has_passive = false;
    let mut has_low_supply = false;
    let mut has_high_supply = false;
    for endpoint in &net.terminals {
        let Some(Behavior::Active(f)) = behavior(resolutions, *endpoint) else {
            continue;
        };
        match f.direction {
            Direction::Output | Direction::Bidirectional => has_logic_driver = true,
            Direction::Passive => has_passive = true,
            Direction::PowerOutput => {
                match power_output_level(project, *endpoint, f.function, &net.name) {
                    RailLevel::Low => has_low_supply = true,
                    RailLevel::High => has_high_supply = true,
                }
            }
            Direction::Input | Direction::PowerInput => {}
        }
    }
    if has_logic_driver {
        return ControlState::Dynamic;
    }
    let is_low = member_ids.iter().any(|id| grounded.contains(id)) || has_low_supply;
    let is_high = member_ids.iter().any(|id| supply_ports.contains(id)) || has_high_supply;
    match (is_low, is_high) {
        (true, false) => ControlState::Rail(RailLevel::Low),
        (false, true) => ControlState::Rail(RailLevel::High),
        (true, true) => ControlState::Dynamic,
        (false, false) => {
            if has_passive {
                ControlState::Dynamic
            } else {
                ControlState::Floating
            }
        }
    }
}

fn net_checks(
    project: &Project,
    net: &Net,
    resolutions: &BTreeMap<Id, Resolution>,
    power_nets: &BTreeSet<Id>,
    control: &ControlContext,
    out: &mut Vec<Finding>,
) {
    let this = ObjectRef::Net { id: net.id };
    let mut active = Vec::new();
    let mut unresolved = Vec::new();
    for endpoint in &net.terminals {
        match behavior(resolutions, *endpoint) {
            Some(Behavior::Active(function)) => active.push((*endpoint, function)),
            Some(Behavior::Unresolved) => unresolved.push(*endpoint),
            None => {}
        }
    }
    let connected = net.terminals.len() >= 2;
    if connected {
        for endpoint in &unresolved {
            out.push(Finding::new(
                FindingCode::ErcUncheckedTerminal,
                format!(
                    "{}: {} has no active function and is not checked.",
                    net.name,
                    terminal(project, *endpoint)
                ),
                vec![
                    this,
                    ObjectRef::Terminal {
                        endpoint: *endpoint,
                    },
                ],
            ));
        }
        // Every pair of drivers, logic outputs and power outputs alike,
        // judged by the one matrix; each kind of fight is reported once per
        // net.
        let mut drivers: Vec<(Id, Driver)> = Vec::new();
        for (endpoint, f) in &active {
            match f.direction {
                Direction::Output | Direction::Bidirectional => {
                    let effective = if f.drive == Drive::TriState
                        && let Some(oe) = f.output_enable
                    {
                        let control_ep = Endpoint {
                            instance: endpoint.instance,
                            terminal: oe.control,
                        };
                        match control.state(control_ep) {
                            ControlState::Floating => {
                                out.push(Finding::new(
                                    FindingCode::ErcFloatingOutputEnable,
                                    format!(
                                        "{}: output enable {} is floating.",
                                        terminal(project, *endpoint),
                                        terminal_short_name(project, control_ep),
                                    ),
                                    vec![
                                        this,
                                        ObjectRef::Terminal {
                                            endpoint: *endpoint,
                                        },
                                        ObjectRef::Terminal {
                                            endpoint: control_ep,
                                        },
                                    ],
                                ));
                                Some(Drive::TriState)
                            }
                            ControlState::Rail(level) => {
                                let enabled = matches!(
                                    (oe.polarity, level),
                                    (EnablePolarity::ActiveHigh, RailLevel::High)
                                        | (EnablePolarity::ActiveLow, RailLevel::Low)
                                );
                                enabled.then_some(Drive::PushPull)
                            }
                            ControlState::Dynamic => Some(Drive::TriState),
                        }
                    } else {
                        Some(f.drive)
                    };
                    if let Some(drive) = effective {
                        drivers.push((endpoint.instance, Driver::Logic(drive)));
                    }
                }
                Direction::PowerOutput => drivers.push((endpoint.instance, Driver::Supply)),
                _ => {}
            }
        }
        let mut fights = BTreeSet::new();
        for (i, (part_a, a)) in drivers.iter().enumerate() {
            for (part_b, b) in drivers.get(i + 1..).unwrap_or_default() {
                // Several power outputs of one part on one net (a
                // connector's paired VBUS contacts, a switch's VOUT pins)
                // are one supply.
                if part_a == part_b && *a == Driver::Supply && *b == Driver::Supply {
                    continue;
                }
                if let Some(fight) = driver_contention(*a, *b) {
                    fights.insert(fight);
                }
            }
        }
        for fight in fights {
            out.push(Finding::new(
                fight.code(),
                fight.message(&net.name),
                vec![this],
            ));
        }
        let has_input = active.iter().any(|(_, f)| f.direction == Direction::Input);
        let has_passive = active
            .iter()
            .any(|(_, f)| f.direction == Direction::Passive);
        let is_grounded = control.grounded_nets.contains(&net.id);
        // A power output or ground rail drives its net: an enable strapped
        // to a rail is driven.
        if has_input && drivers.is_empty() && !has_passive && !is_grounded {
            out.push(Finding::new(
                FindingCode::ErcInputOnlyNet,
                format!("{}: inputs are connected with no driver.", net.name),
                vec![this],
            ));
        }
    }
    // A net with a power port reports a missing source once, as
    // `erc.power_port_undriven`.
    if !power_nets.contains(&net.id) && !active.iter().any(|(_, f)| supplies(f.direction)) {
        for (endpoint, _) in active
            .iter()
            .filter(|(_, f)| f.direction == Direction::PowerInput)
        {
            out.push(Finding::new(
                FindingCode::ErcUndrivenPowerInput,
                format!(
                    "{} has no power-output driver on its net.",
                    terminal(project, *endpoint)
                ),
                vec![ObjectRef::Terminal {
                    endpoint: *endpoint,
                }],
            ));
        }
    }
}

/// How two drivers on one net fight, if they do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Contention {
    /// Two push-pull drivers: each drives high and low against the other.
    PushPull,
    /// A push-pull driver against an open-drain sink: it drives high while
    /// the sink pulls low.
    OpenDrain,
    /// An open-source driver against a push-pull driver or an open-drain
    /// sink: it sources high while the other pulls low.
    OpenSource,
    /// Two power outputs on one net, each regulating it. A parallel supply
    /// meant to share the net (load-sharing regulators, an OR-ing
    /// controller) is a deliberate decision: waive the finding with its
    /// reason.
    Supplies,
}

/// A terminal that drives its net: a logic output with its drive, or a
/// power output, which holds its net at its level as a push-pull driver
/// does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
    Logic(Drive),
    Supply,
}

/// The drive compatibility of two drivers, logic or power, from the one
/// matrix: two supplies fight as [`Contention::Supplies`]; a supply
/// against a logic output fights as a push-pull driver would
/// ([`contention`]). Symmetric.
pub fn driver_contention(a: Driver, b: Driver) -> Option<Contention> {
    match (a, b) {
        (Driver::Supply, Driver::Supply) => Some(Contention::Supplies),
        (Driver::Supply, Driver::Logic(d)) | (Driver::Logic(d), Driver::Supply) => {
            contention(Drive::PushPull, d)
        }
        (Driver::Logic(a), Driver::Logic(b)) => contention(a, b),
    }
}

impl Contention {
    pub fn code(self) -> FindingCode {
        match self {
            Self::PushPull => FindingCode::ErcDriverConflict,
            Self::OpenDrain => FindingCode::ErcOpenDrainContention,
            Self::OpenSource => FindingCode::ErcOpenSourceContention,
            Self::Supplies => FindingCode::ErcPowerOutputConflict,
        }
    }

    fn message(self, net: &str) -> String {
        match self {
            Self::PushPull => format!("{net}: push-pull drivers are connected to each other."),
            Self::OpenDrain => {
                format!("{net}: a push-pull driver shares the net with an open-drain driver.")
            }
            Self::OpenSource => {
                format!("{net}: an open-source driver shares the net with a driver that pulls low.")
            }
            Self::Supplies => format!(
                "{net}: two power outputs drive the net. If they are meant to share it (a parallel supply), waive this with the reason."
            ),
        }
    }
}

/// The drive compatibility matrix, the one place that says which drivers
/// may share a net: open drains wire-AND, open sources wire-OR, tri-state
/// outputs may share a bus with each other, unspecified drive is treated
/// conservatively as a strong push-pull driver, and every pair that can
/// drive the net high and low at once fights. A drive of `None` drives
/// nothing. Symmetric.
pub fn contention(a: Drive, b: Drive) -> Option<Contention> {
    use Drive::{None, OpenDrain, OpenSource, PushPull, TriState, Unspecified};
    match (a, b) {
        (None, _)
        | (_, None)
        | (OpenDrain, OpenDrain)
        | (OpenSource, OpenSource)
        | (TriState, TriState) => Option::None,
        (PushPull | Unspecified, PushPull | Unspecified)
        | (TriState, PushPull | Unspecified)
        | (PushPull | Unspecified, TriState) => Some(Contention::PushPull),
        (PushPull | Unspecified | TriState, OpenDrain)
        | (OpenDrain, PushPull | Unspecified | TriState) => Some(Contention::OpenDrain),
        (OpenSource, PushPull | Unspecified | OpenDrain | TriState)
        | (PushPull | Unspecified | OpenDrain | TriState, OpenSource) => {
            Some(Contention::OpenSource)
        }
    }
}

/// Whether a terminal of `direction` supplies a power net: only a power
/// output does. A passive pin (a capacitor, a connector contact) supplies
/// nothing; a connector that brings power in declares that contact a
/// power output. The one answer for `erc.undriven_power_input` and
/// `erc.power_port_undriven`.
pub fn supplies(direction: Direction) -> bool {
    direction == Direction::PowerOutput
}

/// Every ERC finding of the project, net by net.
pub fn checks(project: &Project) -> Vec<Finding> {
    let resolutions: BTreeMap<Id, Resolution> = project
        .instances
        .iter()
        .filter_map(|i| {
            instances::function_resolution(&project.library, i)
                .ok()
                .map(|r| (i.id, r))
        })
        .collect();
    let ties = instances::ties::rows(project);
    let network = instances::ties::Network::of(&ties);
    let mut out = instances::ties::findings(project, &ties, &network);
    let named_power = labels::power_nets(project);
    let grounded = labels::grounded(project);
    let supply_ports = labels::supply_ports(project);
    let mut power_nets = named_power.clone();
    let mut driven = std::collections::BTreeSet::new();
    let tie_pins: BTreeSet<Endpoint> = ties
        .iter()
        .filter(|t| t.state == crate::library::tie::JumperState::Closed)
        .flat_map(|t| {
            t.ends.keys().map(|&terminal| Endpoint {
                instance: t.instance,
                terminal,
            })
        })
        .collect();
    if !ties.is_empty() {
        driven.extend(grounded.iter().map(|n| network.group(*n)));
        for net in &project.nets {
            if net.terminals.iter().any(|e| {
                !tie_pins.contains(e)
                    && matches!(behavior(&resolutions, *e), Some(Behavior::Active(f)) if supplies(f.direction))
            }) {
                driven.insert(network.group(net.id));
            }
        }
        power_nets.extend(
            project
                .nets
                .iter()
                .filter(|n| driven.contains(&network.group(n.id)))
                .map(|n| n.id),
        );
    }
    if ties.is_empty() {
        let mut control = ControlContext {
            states: BTreeMap::new(),
            grounded_nets: grounded.clone(),
        };
        for net in &project.nets {
            let state = classify_control_net(
                project,
                net,
                &[net.id],
                &resolutions,
                &grounded,
                &supply_ports,
            );
            for endpoint in &net.terminals {
                control.states.insert(*endpoint, state);
            }
        }
        for net in &project.nets {
            net_checks(project, net, &resolutions, &power_nets, &control, &mut out);
        }
    } else {
        // ERC sees the combined terminals, while the stored netlist, class
        // membership, board copper and the physical lengths stay independent.
        let mut groups = BTreeMap::<Id, Vec<&Net>>::new();
        for net in &project.nets {
            groups.entry(network.group(net.id)).or_default().push(net);
        }
        let mut combined: Vec<(Net, Vec<Id>)> = Vec::with_capacity(groups.len());
        let mut control = ControlContext {
            states: BTreeMap::new(),
            grounded_nets: BTreeSet::new(),
        };
        for (id, members) in groups {
            let member_ids: Vec<Id> = members.iter().map(|n| n.id).collect();
            let group = Net {
                id,
                name: members
                    .iter()
                    .map(|n| n.name.as_str())
                    .collect::<Vec<_>>()
                    .join(" / "),
                terminals: members
                    .iter()
                    .flat_map(|n| &n.terminals)
                    .filter(|e| !tie_pins.contains(e))
                    .copied()
                    .collect(),
            };
            if member_ids.iter().any(|n| power_nets.contains(n)) {
                power_nets.insert(id);
            }
            if member_ids.iter().any(|n| grounded.contains(n)) {
                control.grounded_nets.insert(id);
            }
            let state = classify_control_net(
                project,
                &group,
                &member_ids,
                &resolutions,
                &grounded,
                &supply_ports,
            );
            for endpoint in &group.terminals {
                control.states.insert(*endpoint, state);
            }
            combined.push((group, member_ids));
        }
        for (group, member_ids) in &combined {
            let start = out.len();
            net_checks(
                project,
                group,
                &resolutions,
                &power_nets,
                &control,
                &mut out,
            );
            for finding in &mut out[start..] {
                if finding.objects.contains(&ObjectRef::Net { id: group.id }) {
                    finding.objects.extend(
                        member_ids
                            .iter()
                            .filter(|&&n| n != group.id)
                            .map(|&n| ObjectRef::Net { id: n }),
                    );
                }
            }
        }
    }
    labels::checks(
        project,
        &resolutions,
        &network,
        &tie_pins,
        &driven,
        &mut out,
    );
    for instance in &project.instances {
        if let Some(resolution) = resolutions.get(&instance.id) {
            let rules = project
                .library
                .component(instance.component)
                .map(|c| c.definition.pin_rules.as_slice())
                .unwrap_or_default();
            rule_notes(instance, resolution, rules, &mut out);
        }
    }
    instances::blocks::rules::erc_findings(project, &mut out);
    out
}

/// Where a rule came from in its reference document, as a message suffix
/// (" (source: page 16, Table 5)"); empty when the rule names none.
pub(crate) fn rule_source(rules: &[crate::functions::PinRule], rule: crate::ids::RuleId) -> String {
    let Some(source) = rules
        .iter()
        .find(|r| r.id == rule)
        .and_then(|r| r.source.as_ref())
    else {
        return String::new();
    };
    let mut parts = Vec::new();
    if let Some(page) = source.page {
        parts.push(format!("page {page}"));
    }
    if let Some(table) = source
        .table
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        parts.push(table.to_owned());
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" (source: {})", parts.join(", "))
    }
}

/// Pin rule `warn` verdicts (C1): advisory, never blocking. The message
/// keeps the rule's datasheet source.
fn rule_notes(
    instance: &ComponentInstance,
    resolution: &Resolution,
    rules: &[crate::functions::PinRule],
    out: &mut Vec<Finding>,
) {
    for note in &resolution.notes {
        let mut objects = vec![ObjectRef::Instance { id: instance.id }];
        objects.extend(note.terminals.iter().map(|terminal| ObjectRef::Terminal {
            endpoint: Endpoint {
                instance: instance.id,
                terminal: *terminal,
            },
        }));
        out.push(Finding::new(
            FindingCode::ConfigRuleNote,
            format!(
                "{}: {}{}",
                instance.designator,
                note.message,
                rule_source(rules, note.rule)
            ),
            objects,
        ));
    }
}
