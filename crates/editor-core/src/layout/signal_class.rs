//! Unified deterministic electrical [`SignalClass`] resolver for layout,
//! return-path physics, and the 5-stage monotonic autorouter.
//!
//! Basis discipline: ONLY reads authoritative project facts (`ConfirmedElectrical`,
//! `DiffPair`, `LengthGroup`, `SignalRules`, resolved active `TerminalFunctions` /
//! `PinElectrical` / `Resource::interface` via `crate::instances`, schematic
//! `LabelKind::Power`, `project.fills`, and `project.floorplan`). Never guesses
//! from unannotated net names.
use crate::ids::{Id, TerminalId};
use crate::instances::{self, TerminalElectricalSummary};
use crate::model::floorplan::{AreaUse, CorridorNetGroup};
use crate::model::{LabelKind, Project, WireEnd};
use crate::rules::signal::{HIGH_SPEED_EDGE_PS, HIGH_SPEED_RATE_KHZ, SignalClass};
use std::collections::{BTreeMap, BTreeSet};

/// Classify every net in `project` into its deterministic [`SignalClass`].
pub fn classify_all_nets(project: &Project) -> BTreeMap<Id, SignalClass> {
    let ctx = ClassifyContext::of(project);
    let mut out = BTreeMap::new();
    for net in &*project.nets {
        out.insert(net.id, ctx.classify(project, net));
    }
    out
}

/// Classify a single net `net` in `project` into its deterministic [`SignalClass`].
pub fn classify_net_signal_class(project: &Project, net: Id) -> SignalClass {
    let Some(net_def) = project.net(net) else {
        return SignalClass::SlowDigital;
    };
    let ctx = ClassifyContext::of(project);
    ctx.classify(project, net_def)
}

/// Returns true when an interface catalog id names an RF / antenna / coax link.
pub fn is_rf_interface(iface: &str) -> bool {
    let low = iface.trim().to_ascii_lowercase();
    matches!(low.as_str(), "rf" | "antenna" | "ant" | "coax")
        || low.starts_with("rf_")
        || low.starts_with("rf-")
        || low.starts_with("ant_")
        || low.starts_with("ant-")
        || low.starts_with("coax_")
        || low.starts_with("coax-")
}

/// Returns true when an interface catalog id belongs to the fast digital / clock
/// protocol set (`usb*`, `eth*`, `rmii`, `rgmii`, `sdio`, `qspi`, `spi`, `hdmi`,
/// `mipi`, `pcie`, `can`, `clk`, `xtal`, `swd`).
pub fn is_fast_interface(iface: &str) -> bool {
    let low = iface.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    low.starts_with("usb")
        || low.starts_with("eth")
        || low.starts_with("rmii")
        || low.starts_with("rgmii")
        || low.starts_with("sdio")
        || low.starts_with("qspi")
        || low.starts_with("spi")
        || low.starts_with("hdmi")
        || low.starts_with("mipi")
        || low.starts_with("pcie")
        || low.starts_with("can")
        || low.starts_with("clk")
        || low.starts_with("xtal")
        || low.starts_with("swd")
}

/// Returns true when an explicit pin `interface_role` names a fast clock line
/// (excluding slow I2C `scl`).
fn is_fast_clock_role(role: &str) -> bool {
    let low = role.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "sck"
            | "sclk"
            | "ref_clk"
            | "clk"
            | "clk_p"
            | "clk_n"
            | "clkp"
            | "clkn"
            | "mclk"
            | "bclk"
            | "lrclk"
            | "xtal"
            | "osc"
    )
}

struct ClassifyContext {
    length_group_nets: BTreeSet<Id>,
    fast_lane_nets: BTreeSet<Id>,
    quiet_area_nets: BTreeSet<Id>,
    fill_nets: BTreeSet<Id>,
    power_rail_nets: BTreeSet<Id>,
    power_label_nets: BTreeSet<Id>,
    resolved_pins: BTreeMap<Id, BTreeMap<TerminalId, TerminalElectricalSummary>>,
}

impl ClassifyContext {
    fn of(project: &Project) -> Self {
        let mut length_group_nets = BTreeSet::new();
        for group in &project.rules.length_groups {
            for net in group.member_nets(&project.rules) {
                length_group_nets.insert(net);
            }
        }

        let mut fast_lane_nets = BTreeSet::new();
        let mut quiet_area_nets = BTreeSet::new();
        for lm in &project.floorplan.layers {
            for corr in &lm.corridors {
                if !corr.fast_lane {
                    continue;
                }
                for grp in &corr.net_groups {
                    collect_corridor_group_nets(project, grp, &mut fast_lane_nets);
                }
            }
            for area in &lm.areas {
                if !area.uses.contains(&AreaUse::Quiet) {
                    continue;
                }
                for &nid in &area.members.nets {
                    quiet_area_nets.insert(nid);
                }
                if !area.members.groups.is_empty() {
                    for net in &*project.nets {
                        if let Some(cid) = super::net_class(project, net.id)
                            && let Some(c) = project.rules.class(cid)
                            && area
                                .members
                                .groups
                                .iter()
                                .any(|g| g.eq_ignore_ascii_case(&c.name))
                        {
                            quiet_area_nets.insert(net.id);
                        }
                    }
                }
            }
        }

        let mut fill_nets = BTreeSet::new();
        for fill in &project.fills {
            if let Some(nid) = fill.net {
                fill_nets.insert(nid);
            }
        }

        let mut power_rail_nets = BTreeSet::new();
        for rail in &project.floorplan.power {
            power_rail_nets.insert(rail.net);
            if let Some(ret) = rail.return_net {
                power_rail_nets.insert(ret);
            }
        }

        let power_label_nets = collect_power_label_nets(project);

        let mut resolved_pins = BTreeMap::new();
        for inst in &*project.instances {
            let summary = instances::resolve_terminal_electrical(&project.library, inst);
            if !summary.is_empty() {
                resolved_pins.insert(inst.id, summary);
            }
        }

        Self {
            length_group_nets,
            fast_lane_nets,
            quiet_area_nets,
            fill_nets,
            power_rail_nets,
            power_label_nets,
            resolved_pins,
        }
    }

    fn classify(&self, project: &Project, net: &crate::model::Net) -> SignalClass {
        let nid = net.id;
        let class_id = project.rules.class_of(nid, &net.name);
        let class_def = class_id.and_then(|id| project.rules.class(id));
        let class_elec = class_def.and_then(|c| c.electrical.as_ref());
        let net_override = project.rules.net_profile(nid);

        // 1. Explicit ConfirmedElectrical.signal_class (per-net > NetClass).
        if let Some(sc) = net_override.and_then(|ov| ov.signal_class) {
            return sc;
        }
        if let Some(sc) = class_elec.and_then(|ce| ce.signal_class) {
            return sc;
        }

        // Collect pin-level summaries on this net once.
        let mut pin_power = false;
        let mut pin_analog = false;
        let mut pin_rf_iface = false;
        let mut pin_fast_iface = false;
        let mut pin_fast_clock_role = false;
        let mut pin_fast_electrical = false;
        for ep in &net.terminals {
            let Some(summary) = self
                .resolved_pins
                .get(&ep.instance)
                .and_then(|m| m.get(&ep.terminal))
            else {
                continue;
            };
            if summary.is_power {
                pin_power = true;
            }
            if summary.is_analog {
                pin_analog = true;
            }
            if let Some(iface) = summary.interface.as_deref() {
                if is_rf_interface(iface) {
                    pin_rf_iface = true;
                }
                if is_fast_interface(iface) {
                    pin_fast_iface = true;
                }
            }
            if let Some(role) = summary.interface_role.as_deref()
                && is_fast_clock_role(role)
            {
                pin_fast_clock_role = true;
            }
            if summary.min_edge_ps.is_some_and(|e| e <= HIGH_SPEED_EDGE_PS)
                || summary
                    .max_rate_khz
                    .is_some_and(|r| r >= HIGH_SPEED_RATE_KHZ)
            {
                pin_fast_electrical = true;
            }
        }

        let confirmed_iface = net_override
            .and_then(|ov| ov.interface.as_deref())
            .or_else(|| class_elec.and_then(|ce| ce.interface.as_deref()));
        let has_rf_iface = confirmed_iface.is_some_and(is_rf_interface) || pin_rf_iface;
        let has_fast_iface = confirmed_iface.is_some_and(is_fast_interface) || pin_fast_iface;

        // 2. Explicit high-speed / RF rules.
        let diff_pair = project.rules.pair_of(nid);
        let mut signal = project.rules.signal(class_id);
        if let Some(pair) = diff_pair {
            let p_class = super::net_class(project, pair.positive);
            signal = pair.signal(project.rules.signal(p_class));
        }

        if diff_pair.is_some() || signal.diff_impedance.is_some() {
            return SignalClass::HighSpeedDiff;
        }
        if signal.impedance.is_some() && has_rf_iface {
            return SignalClass::Rf;
        }
        let confirmed_fast_edge = net_override
            .and_then(|ov| ov.min_edge_ps)
            .or_else(|| class_elec.and_then(|ce| ce.min_edge_ps))
            .is_some_and(|e| e <= HIGH_SPEED_EDGE_PS);
        let confirmed_fast_rate = net_override
            .and_then(|ov| ov.max_rate_khz)
            .or_else(|| class_elec.and_then(|ce| ce.max_rate_khz))
            .is_some_and(|r| r >= HIGH_SPEED_RATE_KHZ);
        if self.length_group_nets.contains(&nid)
            || signal.needs_unbroken_reference
            || signal.impedance.is_some()
            || self.fast_lane_nets.contains(&nid)
            || confirmed_fast_edge
            || confirmed_fast_rate
        {
            return SignalClass::FastDigitalClock;
        }

        // 3. Authoritative pin / schematic / fill / floorplan attributes.
        if self.fill_nets.contains(&nid)
            || self.power_rail_nets.contains(&nid)
            || self.power_label_nets.contains(&nid)
            || pin_power
        {
            return SignalClass::PowerGround;
        }
        if has_rf_iface {
            return SignalClass::Rf;
        }
        if pin_analog || self.quiet_area_nets.contains(&nid) {
            return SignalClass::SensitiveAnalog;
        }
        if pin_fast_electrical || has_fast_iface || pin_fast_clock_role {
            return SignalClass::FastDigitalClock;
        }

        // 4. Deterministic fallback (never guesses from unannotated net names).
        SignalClass::SlowDigital
    }
}

fn collect_corridor_group_nets(project: &Project, grp: &CorridorNetGroup, out: &mut BTreeSet<Id>) {
    match grp {
        CorridorNetGroup::Net { net } => {
            out.insert(*net);
        }
        CorridorNetGroup::DiffPair { pair } => {
            if let Some(dp) = project.rules.diff_pair(*pair) {
                out.insert(dp.positive);
                out.insert(dp.negative);
            }
        }
        CorridorNetGroup::LengthGroup { group } => {
            if let Some(lg) = project.rules.length_group(*group) {
                for nid in lg.member_nets(&project.rules) {
                    out.insert(nid);
                }
            }
        }
        CorridorNetGroup::NetClass { class } => {
            for net in &*project.nets {
                if super::net_class(project, net.id) == Some(*class) {
                    out.insert(net.id);
                }
            }
        }
        CorridorNetGroup::Label { name } => {
            for net in &*project.nets {
                if net.name == *name {
                    out.insert(net.id);
                }
            }
        }
    }
}

/// Collect net IDs carrying a declarative schematic `LabelKind::Power` symbol,
/// matching both by authoritative power-label name and by direct wire adjacency
/// to a net's terminals (without importing `crate::nets`).
fn collect_power_label_nets(project: &Project) -> BTreeSet<Id> {
    let mut out = BTreeSet::new();
    let mut power_label_names: BTreeSet<&str> = BTreeSet::new();
    let mut power_label_ids: BTreeSet<Id> = BTreeSet::new();
    for label in &project.labels {
        if matches!(label.kind, LabelKind::Power { .. }) {
            power_label_names.insert(label.name.as_str());
            power_label_ids.insert(label.id);
        }
    }
    if power_label_ids.is_empty() {
        return out;
    }
    for net in &*project.nets {
        if power_label_names.contains(net.name.as_str()) {
            out.insert(net.id);
        }
    }
    // Also catch any net directly wired to a power label even if renamed.
    let mut wire_power_pins: BTreeSet<(Id, TerminalId)> = BTreeSet::new();
    for wire in &project.wires {
        let a_pwr = matches!(wire.from, WireEnd::Label(l) if power_label_ids.contains(&l.label));
        let b_pwr = matches!(wire.to, WireEnd::Label(l) if power_label_ids.contains(&l.label));
        if a_pwr && let WireEnd::Terminal(p) = wire.to {
            wire_power_pins.insert((p.instance, p.terminal));
        }
        if b_pwr && let WireEnd::Terminal(p) = wire.from {
            wire_power_pins.insert((p.instance, p.terminal));
        }
    }
    if !wire_power_pins.is_empty() {
        for net in &*project.nets {
            if net
                .terminals
                .iter()
                .any(|ep| wire_power_pins.contains(&(ep.instance, ep.terminal)))
            {
                out.insert(net.id);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::{
        Direction, Drive, Function, PinElectrical, Resource, ResourceRole, Role, SignalKind,
        TerminalFunctions,
    };
    use crate::ids::{
        ComponentRef, DefinitionId, Endpoint, FunctionId, ResourceId, Revision, RoleId, SheetId,
        SymbolRef, UnitId,
    };
    use crate::library::{
        ComponentDefinition, DefinitionMeta, Outline, Published, Rotation, SymbolDefinition,
        Terminal, TerminalClass, Unit,
    };
    use crate::model::fill::{Fill, FillRegion, FillSpec};
    use crate::model::floorplan::{AreaMembers, LayerMap, PlanArea, PlanCorridor};
    use crate::model::{
        ComponentInstance, CopperLayer, Label, LabelKind, Net, PowerStyle, Project,
    };
    use crate::rules::signal::{DiffPairSpec, LengthGroupSpec, RoutingStage, SignalRules};
    use crate::rules::{ConfirmedElectrical, NetClassSpec, RulesCommand};
    use crate::units::{Nm, PointNm};

    fn fixed_fn(f: Function) -> TerminalFunctions {
        TerminalFunctions {
            functions: vec![f],
            design_default: None,
            gpio: None,
            options: Vec::new(),
        }
    }

    fn make_fn(
        id: u32,
        label: &str,
        direction: Direction,
        signal: SignalKind,
        drive: Drive,
        resource_role: Option<ResourceRole>,
        electrical: Option<PinElectrical>,
    ) -> Function {
        Function {
            id: FunctionId(id),
            label: label.into(),
            direction,
            signal,
            drive,
            resource_role,
            mux: None,
            mux_table: None,
            source: None,
            electrical,
            output_enable: None,
        }
    }

    fn add_test_component(
        project: &mut Project,
        comp_id: u64,
        terminals: Vec<Terminal>,
        resources: Vec<Resource>,
    ) -> (ComponentRef, DefinitionId) {
        let comp_def_id = DefinitionId(comp_id);
        let sym_id = DefinitionId(comp_id + 1000);
        project.library.symbols.push(Published {
            id: sym_id,
            revision: Revision::FIRST,
            meta: DefinitionMeta {
                name: format!("Sym{comp_id}"),
                ..Default::default()
            },
            definition: SymbolDefinition {
                component: comp_def_id,
                next_local: 100,
                pin_text_height_nm: crate::library::graphics::PIN_TEXT_HEIGHT,
                units: vec![Unit {
                    id: UnitId(1),
                    label: "A".into(),
                    graphics: Vec::new(),
                    pins: Vec::new(),
                }],
            },
        });
        let cref = ComponentRef::new(comp_def_id, Revision::FIRST);
        project.library.components.push(Published {
            id: comp_def_id,
            revision: Revision::FIRST,
            meta: DefinitionMeta {
                name: format!("Comp{comp_id}"),
                ..Default::default()
            },
            definition: ComponentDefinition {
                next_local: 500,
                designator_prefix: "U".into(),
                terminals,
                resources,
                representations: vec![SymbolRef::new(sym_id, Revision::FIRST)],
                ..ComponentDefinition::default()
            },
        });
        (cref, sym_id)
    }

    fn add_inst(
        project: &mut Project,
        id: Id,
        des: &str,
        comp: ComponentRef,
        sym: DefinitionId,
    ) -> Id {
        project.instances.push(ComponentInstance {
            ties: BTreeMap::new(),
            id,
            designator: des.into(),
            component: comp,
            properties: BTreeMap::new(),
            representation: sym,
            physical: None,
            unused_units: BTreeSet::new(),
            no_connect: BTreeSet::new(),
            functions: BTreeMap::new(),
            part: None,
            alternates: Vec::new(),
            pin_config: BTreeMap::new(),
            marking: Default::default(),
            text_placements: BTreeMap::new(),
            board_only: false,
            population: Default::default(),
            bom_excluded: false,
            placement_excluded: false,
            companion_of: None,
        });
        id
    }

    fn add_net(project: &mut Project, id: Id, name: &str, pins: &[(Id, u32)]) -> Id {
        project.nets.push(Net {
            id,
            name: name.into(),
            terminals: pins
                .iter()
                .map(|&(instance, term)| Endpoint {
                    instance,
                    terminal: TerminalId(term),
                })
                .collect(),
        });
        id
    }

    #[test]
    fn signal_class_helper_methods_match_spec() {
        assert_eq!(
            SignalClass::PowerGround.routing_stage(),
            RoutingStage::Power
        );
        assert_eq!(SignalClass::Rf.routing_stage(), RoutingStage::Critical);
        assert_eq!(
            SignalClass::HighSpeedDiff.routing_stage(),
            RoutingStage::Critical
        );
        assert_eq!(
            SignalClass::FastDigitalClock.routing_stage(),
            RoutingStage::Critical
        );
        assert_eq!(
            SignalClass::SensitiveAnalog.routing_stage(),
            RoutingStage::Critical
        );
        assert_eq!(SignalClass::SlowDigital.routing_stage(), RoutingStage::Slow);

        assert_eq!(SignalClass::Rf.return_path_weight(), 10.0);
        assert_eq!(SignalClass::HighSpeedDiff.return_path_weight(), 8.0);
        assert_eq!(SignalClass::FastDigitalClock.return_path_weight(), 4.0);
        assert_eq!(SignalClass::SensitiveAnalog.return_path_weight(), 3.0);
        assert_eq!(SignalClass::SlowDigital.return_path_weight(), 0.2);
        assert_eq!(SignalClass::PowerGround.return_path_weight(), 0.0);

        assert_eq!(SignalClass::Rf.stitch_radius_mm(), Some(2.0));
        assert_eq!(SignalClass::HighSpeedDiff.stitch_radius_mm(), Some(2.0));
        assert_eq!(SignalClass::FastDigitalClock.stitch_radius_mm(), Some(3.0));
        assert_eq!(SignalClass::SensitiveAnalog.stitch_radius_mm(), Some(3.0));
        assert_eq!(SignalClass::SlowDigital.stitch_radius_mm(), None);
        assert_eq!(SignalClass::PowerGround.stitch_radius_mm(), None);
    }

    #[test]
    fn precedence_confirmed_override_beats_rules_and_pins()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut p = Project::default();
        let n_dp = add_net(&mut p, 1, "NET_A", &[]);
        let n_dm = add_net(&mut p, 2, "NET_B", &[]);
        let n_rf = add_net(&mut p, 3, "NET_RF", &[]);
        let n_lg = add_net(&mut p, 4, "NET_LG", &[]);
        let n_unannotated = add_net(&mut p, 5, "USB_CLK_SPI_GND", &[]);

        // Diff pair -> HighSpeedDiff by default.
        crate::rules::apply(
            &mut p.rules,
            RulesCommand::AddDiffPair {
                pair: DiffPairSpec {
                    name: "PAIR0".into(),
                    positive: n_dp,
                    negative: n_dm,
                    target: None,
                },
            },
        )?;
        assert_eq!(
            classify_net_signal_class(&p, n_dp),
            SignalClass::HighSpeedDiff
        );

        // Class confirmed signal_class overridden by per-net confirmed signal_class.
        let cid = crate::rules::apply(
            &mut p.rules,
            RulesCommand::AddNetClass {
                class: NetClassSpec {
                    name: "OverrideClass".into(),
                    electrical: Some(ConfirmedElectrical {
                        signal_class: Some(SignalClass::SensitiveAnalog),
                        source: "spec".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
        )?
        .ok_or("missing NetClassId")?;
        crate::rules::apply(
            &mut p.rules,
            RulesCommand::AssignNets {
                nets: vec![n_dp, n_dm],
                class: Some(cid),
            },
        )?;
        assert_eq!(
            classify_net_signal_class(&p, n_dp),
            SignalClass::SensitiveAnalog
        );
        crate::rules::apply(
            &mut p.rules,
            RulesCommand::SetNetProfile {
                net: n_dp,
                profile: Some(ConfirmedElectrical {
                    signal_class: Some(SignalClass::Rf),
                    source: "user".into(),
                    ..Default::default()
                }),
            },
        )?;
        assert_eq!(classify_net_signal_class(&p, n_dp), SignalClass::Rf);
        assert_eq!(
            classify_net_signal_class(&p, n_dm),
            SignalClass::SensitiveAnalog
        );

        // Impedance + RF interface -> Rf.
        let rf_cls = crate::rules::apply(
            &mut p.rules,
            RulesCommand::AddNetClass {
                class: NetClassSpec {
                    name: "RF50".into(),
                    signal: SignalRules {
                        impedance: Some(50.0),
                        ..Default::default()
                    },
                    electrical: Some(ConfirmedElectrical {
                        interface: Some("rf".into()),
                        source: "rf spec".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
        )?
        .ok_or("missing RF NetClassId")?;
        crate::rules::apply(
            &mut p.rules,
            RulesCommand::AssignNets {
                nets: vec![n_rf],
                class: Some(rf_cls),
            },
        )?;
        assert_eq!(classify_net_signal_class(&p, n_rf), SignalClass::Rf);

        // LengthGroup -> FastDigitalClock.
        crate::rules::apply(
            &mut p.rules,
            RulesCommand::AddLengthGroup {
                group: LengthGroupSpec {
                    name: "BUS0".into(),
                    nets: vec![n_lg],
                    pairs: Vec::new(),
                    target_nm: Some(crate::units::Nm::from_mm_f64_rounded(25.0)?),
                    tolerance_nm: crate::units::Nm::from_mm_f64_rounded(0.5)?,
                },
            },
        )?;
        assert_eq!(
            classify_net_signal_class(&p, n_lg),
            SignalClass::FastDigitalClock
        );

        // Unannotated net name MUST NOT be guessed in core -> SlowDigital!
        assert_eq!(
            classify_net_signal_class(&p, n_unannotated),
            SignalClass::SlowDigital
        );
        Ok(())
    }

    #[test]
    fn classifies_from_terminal_functions_fills_power_labels_and_floorplan() {
        let mut p = Project::default();
        let spi_res = Resource {
            id: ResourceId(1),
            label: "SPI1".into(),
            kind: Some("spi".into()),
            interface: Some("spi".into()),
            roles: vec![Role {
                id: RoleId(1),
                label: "MOSI".into(),
                capacity: 1,
                required_when_used: false,
                signal: None,
                interface_role: Some("mosi".into()),
            }],
        };
        let spi_fn = make_fn(
            1,
            "SPI1_MOSI",
            Direction::Output,
            SignalKind::Digital,
            Drive::PushPull,
            Some(ResourceRole {
                resource: ResourceId(1),
                role: RoleId(1),
            }),
            None,
        );
        let fast_edge_fn = make_fn(
            2,
            "FAST_IO",
            Direction::Output,
            SignalKind::Digital,
            Drive::PushPull,
            None,
            Some(PinElectrical {
                min_edge_ps: Some(1_500),
                ..Default::default()
            }),
        );
        let analog_fn = make_fn(
            3,
            "ADC_IN",
            Direction::Input,
            SignalKind::Analog,
            Drive::None,
            None,
            None,
        );
        let power_fn = make_fn(
            4,
            "VDD",
            Direction::PowerInput,
            SignalKind::Power,
            Drive::None,
            None,
            None,
        );
        let slow_fn = make_fn(
            5,
            "GPIO0",
            Direction::Bidirectional,
            SignalKind::Digital,
            Drive::PushPull,
            None,
            None,
        );
        let terminals = vec![
            Terminal {
                id: TerminalId(1),
                name: "1".into(),
                class: TerminalClass::Electrical(fixed_fn(spi_fn)),
                note: None,
            },
            Terminal {
                id: TerminalId(2),
                name: "2".into(),
                class: TerminalClass::Electrical(fixed_fn(fast_edge_fn)),
                note: None,
            },
            Terminal {
                id: TerminalId(3),
                name: "3".into(),
                class: TerminalClass::Electrical(fixed_fn(analog_fn)),
                note: None,
            },
            Terminal {
                id: TerminalId(4),
                name: "4".into(),
                class: TerminalClass::Electrical(fixed_fn(power_fn)),
                note: None,
            },
            Terminal {
                id: TerminalId(5),
                name: "5".into(),
                class: TerminalClass::Electrical(fixed_fn(slow_fn)),
                note: None,
            },
        ];
        let (comp, sym) = add_test_component(&mut p, 10, terminals, vec![spi_res]);
        let u1 = add_inst(&mut p, 100, "U1", comp, sym);

        let n_spi = add_net(&mut p, 10, "N10", &[(u1, 1)]);
        let n_fast = add_net(&mut p, 11, "N11", &[(u1, 2)]);
        let n_ana = add_net(&mut p, 12, "N12", &[(u1, 3)]);
        let n_pwr_pin = add_net(&mut p, 13, "N13", &[(u1, 4)]);
        let n_slow = add_net(&mut p, 14, "N14", &[(u1, 5)]);
        let n_fill = add_net(&mut p, 15, "N15", &[]);
        let n_pwr_lbl = add_net(&mut p, 16, "MY_RAIL", &[]);
        let n_quiet = add_net(&mut p, 17, "N17", &[]);
        let n_fast_lane = add_net(&mut p, 18, "N18", &[]);

        p.fills.push(Fill::from_spec(
            500,
            FillSpec {
                name: "P".into(),
                net: Some(n_fill),
                layer: CopperLayer::Inner(1),
                region: FillRegion::Board,
                outline: Outline::from_polygon_mm(&[
                    [0.0, 0.0],
                    [10.0, 0.0],
                    [10.0, 10.0],
                    [0.0, 10.0],
                ])
                .unwrap_or_default(),
                priority: 0,
                settings: Default::default(),
            },
        ));
        p.labels.push(Label {
            id: 600,
            sheet: SheetId::FIRST,
            name: "MY_RAIL".into(),
            kind: LabelKind::Power {
                style: PowerStyle::Bar,
            },
            position: PointNm::default(),
            rotation: Rotation::R0,
            manual: false,
            bus: None,
        });
        p.floorplan.layers.push(LayerMap {
            layer: CopperLayer::Top,
            corners: Vec::new(),
            edges: Vec::new(),
            areas: vec![PlanArea {
                id: 700,
                name: "QuietZone".into(),
                boundary: Vec::new(),
                holes: Vec::new(),
                uses: vec![AreaUse::Quiet],
                function: None,
                members: AreaMembers {
                    nets: vec![n_quiet],
                    ..Default::default()
                },
                pour_net: None,
                purpose: String::new(),
                rationale: None,
            }],
            corridors: vec![PlanCorridor {
                id: 701,
                name: "FastLane".into(),
                net_groups: vec![CorridorNetGroup::Net { net: n_fast_lane }],
                spine: vec![PointNm::default()],
                width_nm: Nm::default(),
                start_order: Vec::new(),
                end_order: Vec::new(),
                reference_layer: None,
                crossing: Default::default(),
                fast_lane: true,
                rationale: None,
            }],
        });

        let map = classify_all_nets(&p);
        assert_eq!(map.get(&n_spi), Some(&SignalClass::FastDigitalClock));
        assert_eq!(map.get(&n_fast), Some(&SignalClass::FastDigitalClock));
        assert_eq!(map.get(&n_ana), Some(&SignalClass::SensitiveAnalog));
        assert_eq!(map.get(&n_pwr_pin), Some(&SignalClass::PowerGround));
        assert_eq!(map.get(&n_slow), Some(&SignalClass::SlowDigital));
        assert_eq!(map.get(&n_fill), Some(&SignalClass::PowerGround));
        assert_eq!(map.get(&n_pwr_lbl), Some(&SignalClass::PowerGround));
        assert_eq!(map.get(&n_quiet), Some(&SignalClass::SensitiveAnalog));
        assert_eq!(map.get(&n_fast_lane), Some(&SignalClass::FastDigitalClock));
    }
}
