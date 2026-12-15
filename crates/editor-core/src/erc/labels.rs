//! Label, hierarchy, power-port and wire-end rules
//! (docs/schematic-capture.md, "ERC").
//!
//! - `erc.wire_end_free`: a wire end attached to nothing.
//! - `erc.label_unconnected`: a label or power port with no wire on it.
//! - `erc.global_label_single`: a global label whose name no other global
//!   label or power port shares, so it joins nothing off its sheet.
//! - `erc.hierarchy_mismatch`: a sheet pin without a hierarchical label of
//!   its name on the child sheet, or a hierarchical label without a sheet
//!   pin of its name on the symbol that uses its sheet.
//! - `erc.label_conflict`: a net carrying two or more different global
//!   names (power ports and global labels), or two or more different local
//!   label names on one sheet. The net takes the first name by the naming
//!   rule; the others are probably a mistake.
//! - `erc.power_port_undriven`: a net with a power port and power inputs
//!   but no supply: no power output ([`super::supplies`]; a passive pin
//!   supplies nothing). It replaces `erc.undriven_power_input` on such a
//!   net, so each cause is reported once. A net with a ground port is the
//!   reference node, which nothing supplies, and is not reported.
use crate::diagnostics::FindingCode;
use crate::diagnostics::{Finding, ObjectRef};
use crate::functions::{Direction, Resolution};
use crate::ids::{Id, SheetId};
use crate::model::{BusKind, LabelKind, PowerStyle, Project, WireEnd};
use crate::nets::{self, NameKind};
use std::collections::{BTreeMap, BTreeSet};

fn sheet_name(project: &Project, sheet: SheetId) -> String {
    project
        .sheet(sheet)
        .map_or_else(|| "a missing sheet".into(), |s| s.name.clone())
}

/// Nets carrying a power port.
pub(super) fn power_nets(project: &Project) -> BTreeSet<Id> {
    nets::name_sources(project)
        .into_iter()
        .filter(|(_, sources)| sources.iter().any(|s| s.kind == NameKind::Power))
        .map(|(net, _)| net)
        .collect()
}

pub(super) fn checks(
    project: &Project,
    resolutions: &BTreeMap<Id, Resolution>,
    network: &crate::instances::ties::Network,
    tie_pins: &BTreeSet<crate::Endpoint>,
    driven_groups: &BTreeSet<Id>,
    out: &mut Vec<Finding>,
) {
    let wired: BTreeSet<WireEnd> = project
        .wires
        .iter()
        .flat_map(|w| [w.from, w.to])
        .filter(|e| e.terminal().is_none())
        .collect();
    for label in &project.labels {
        let pos = [label.position.x_nm.get(), label.position.y_nm.get()];
        let connected = wired.contains(&WireEnd::label(label.id))
            || if label.bus.is_some() {
                nets::bus::point_on_any_bus_nm(project, label.sheet, pos)
            } else {
                nets::bus::point_on_any_entry_tap_nm(project, label.sheet, pos)
            };
        if !connected {
            out.push(Finding::new(
                FindingCode::ErcLabelUnconnected,
                format!(
                    "{} {} on {} has no wire.",
                    capitalised(label.kind.noun()),
                    label.name,
                    sheet_name(project, label.sheet)
                ),
                vec![ObjectRef::Label { id: label.id }],
            ));
        }
    }
    // Global names and how many global labels and power ports carry each.
    let global_key = |label: &crate::model::Label| {
        label
            .bus
            .as_ref()
            .map_or_else(|| label.name.to_lowercase(), BusKind::match_key)
    };
    let mut global: BTreeMap<String, (usize, bool)> = BTreeMap::new();
    for label in &project.labels {
        if label.kind.is_global() {
            let entry = global.entry(global_key(label)).or_default();
            entry.0 += usize::from(project.is_root_sheet(label.sheet))
                + project
                    .sheets
                    .uses
                    .iter()
                    .filter(|u| u.definition == label.sheet)
                    .count();
            entry.1 |= matches!(label.kind, LabelKind::Power { .. });
        }
    }
    for label in &project.labels {
        let active_sheet = project.is_root_sheet(label.sheet)
            || project
                .sheets
                .uses
                .iter()
                .any(|u| u.definition == label.sheet);
        if active_sheet
            && matches!(label.kind, LabelKind::Global { .. })
            && global.get(&global_key(label)) == Some(&(1, false))
        {
            out.push(Finding::new(
                FindingCode::ErcGlobalLabelSingle,
                format!(
                    "Global label {} on {} is used only once.",
                    label.name,
                    sheet_name(project, label.sheet)
                ),
                vec![ObjectRef::Label { id: label.id }],
            ));
        }
    }
    for wire in &project.wires {
        for end in [wire.from, wire.to] {
            if let WireEnd::Free(free) = end {
                let p = [free.free.x_nm.get(), free.free.y_nm.get()];
                if nets::bus::point_on_any_entry_tap_nm(project, wire.sheet, p) {
                    continue;
                }
                let at = free.point();
                out.push(Finding::new(
                    FindingCode::ErcWireEndFree,
                    format!(
                        "Wire end at ({}, {}) mm on {} is not connected.",
                        at[0],
                        at[1],
                        sheet_name(project, wire.sheet)
                    ),
                    vec![ObjectRef::Wire { id: wire.id }],
                ));
            }
        }
    }
    hierarchy(project, out);
    buses(project, out);
    conflicts(project, out);
    power(project, resolutions, network, tie_pins, driven_groups, out);
}

fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn port_key(name: &str, bus: Option<&BusKind>) -> String {
    bus.map_or_else(|| name.to_lowercase(), BusKind::match_key)
}

fn hierarchy(project: &Project, out: &mut Vec<Finding>) {
    let mut ports: BTreeSet<(SheetId, String)> = BTreeSet::new();
    for label in &project.labels {
        if matches!(label.kind, LabelKind::Hierarchical { .. }) {
            ports.insert((label.sheet, port_key(&label.name, label.bus.as_ref())));
        }
    }
    for symbol in &project.sheet_symbols {
        let child = sheet_name(project, symbol.child);
        for pin in &symbol.pins {
            let key = port_key(&pin.name, pin.bus.as_ref());
            if !ports.contains(&(symbol.child, key)) {
                out.push(Finding::new(
                    FindingCode::ErcHierarchyMismatch,
                    format!(
                        "Sheet pin {} has no hierarchical label on {child}.",
                        pin.name
                    ),
                    vec![ObjectRef::SheetPin { id: pin.id }],
                ));
            }
        }
    }
    for label in &project.labels {
        if !matches!(label.kind, LabelKind::Hierarchical { .. }) {
            continue;
        }
        let label_key = port_key(&label.name, label.bus.as_ref());
        let parents: Vec<_> = project
            .sheet_symbols
            .iter()
            .filter(|s| s.child == label.sheet)
            .collect();
        if parents.is_empty() && project.is_root_sheet(label.sheet) {
            out.push(Finding::new(
                FindingCode::ErcHierarchyMismatch,
                format!(
                    "Hierarchical label {} on {} has no sheet pin.",
                    label.name,
                    sheet_name(project, label.sheet)
                ),
                vec![ObjectRef::Label { id: label.id }],
            ));
        }
        for parent in parents {
            if !parent
                .pins
                .iter()
                .any(|pin| port_key(&pin.name, pin.bus.as_ref()) == label_key)
            {
                let channel = parent
                    .name
                    .as_deref()
                    .map_or_else(|| sheet_name(project, label.sheet), str::to_owned);
                out.push(Finding::new(
                    crate::diagnostics::FindingCode::ErcHierarchyMismatch,
                    format!(
                        "Hierarchical label {} on {channel} has no sheet pin.",
                        label.name
                    ),
                    vec![
                        ObjectRef::Label { id: label.id },
                        ObjectRef::SheetSymbol { id: parent.id },
                    ],
                ));
            }
        }
    }
}

struct BusSide<'a> {
    kind: &'a BusKind,
    label: Option<&'a str>,
}

fn check_bus_pair(
    project: &Project,
    a: BusSide<'_>,
    b: BusSide<'_>,
    context: &str,
    objects: Vec<ObjectRef>,
    out: &mut Vec<Finding>,
) {
    match (a.kind, b.kind) {
        (BusKind::Vector { base: ba, .. }, BusKind::Vector { base: bb, .. }) => {
            if !ba.eq_ignore_ascii_case(bb) || !nets::bus::vector_ranges_match(a.kind, b.kind) {
                out.push(Finding::new(
                    FindingCode::ErcBusWidthMismatch,
                    format!(
                        "Bus width mismatch on {context}: {} does not match {}.",
                        a.kind.display_name(),
                        b.kind.display_name()
                    ),
                    objects,
                ));
            }
        }
        (BusKind::Harness { name: ha }, BusKind::Harness { name: hb }) => {
            let members_a = nets::bus::expand_bus_kind(a.kind, a.label, &project.harnesses);
            let members_b = nets::bus::expand_bus_kind(b.kind, b.label, &project.harnesses);
            let same_members = match (members_a, members_b) {
                (Some(ma), Some(mb)) => {
                    let sa: BTreeSet<String> = ma.into_iter().map(|s| s.to_lowercase()).collect();
                    let sb: BTreeSet<String> = mb.into_iter().map(|s| s.to_lowercase()).collect();
                    sa == sb
                }
                _ => true,
            };
            if !ha.eq_ignore_ascii_case(hb) || !same_members {
                out.push(Finding::new(
                    FindingCode::ErcHarnessMismatch,
                    format!("Harness mismatch on {context}: {ha} does not match {hb}.",),
                    objects,
                ));
            }
        }
        (BusKind::Harness { .. }, BusKind::Vector { .. })
        | (BusKind::Vector { .. }, BusKind::Harness { .. }) => {
            out.push(Finding::new(
                FindingCode::ErcHarnessMismatch,
                format!(
                    "Harness mismatch on {context}: {} cannot connect to {}.",
                    a.kind.display_name(),
                    b.kind.display_name()
                ),
                objects,
            ));
        }
    }
}

fn buses(project: &Project, out: &mut Vec<Finding>) {
    // 1. Undefined harnesses on buses, bus labels and bus sheet pins.
    for b in &project.buses {
        if let BusKind::Harness { name } = &b.kind
            && nets::bus::expand_bus_kind(&b.kind, b.label.as_deref(), &project.harnesses).is_none()
        {
            out.push(Finding::new(
                FindingCode::ErcHarnessMismatch,
                format!(
                    "Bus harness {name} on {} is not defined.",
                    sheet_name(project, b.sheet)
                ),
                vec![ObjectRef::Sheet { sheet: b.sheet }],
            ));
        }
    }
    for label in &project.labels {
        if let Some(kind @ BusKind::Harness { name }) = &label.bus
            && nets::bus::expand_bus_kind(kind, Some(&label.name), &project.harnesses).is_none()
        {
            out.push(Finding::new(
                FindingCode::ErcHarnessMismatch,
                format!(
                    "Harness label {name} on {} is not defined.",
                    sheet_name(project, label.sheet)
                ),
                vec![ObjectRef::Label { id: label.id }],
            ));
        }
    }
    for symbol in &project.sheet_symbols {
        for pin in &symbol.pins {
            if let Some(kind @ BusKind::Harness { name }) = &pin.bus
                && nets::bus::expand_bus_kind(kind, Some(&pin.name), &project.harnesses).is_none()
            {
                out.push(Finding::new(
                    FindingCode::ErcHarnessMismatch,
                    format!(
                        "Harness sheet pin {name} on {} is not defined.",
                        sheet_name(project, symbol.sheet)
                    ),
                    vec![ObjectRef::SheetPin { id: pin.id }],
                ));
            }
        }
    }

    // 2. Invalid bus-entry members.
    for entry in &project.bus_entries {
        let Some(bus) = project.bus(entry.bus) else {
            continue;
        };
        if nets::bus::expand_bus_kind(&bus.kind, bus.label.as_deref(), &project.harnesses).is_none()
        {
            continue;
        }
        if nets::bus::resolve_bus_member(
            &bus.kind,
            bus.label.as_deref(),
            &entry.member,
            &project.harnesses,
        )
        .is_none()
        {
            let bus_name = bus
                .label
                .as_deref()
                .map_or_else(|| bus.kind.display_name(), str::to_owned);
            out.push(Finding::new(
                FindingCode::ErcBusMemberInvalid,
                format!(
                    "Bus entry {} is not a member of bus {bus_name} on {}.",
                    entry.member,
                    sheet_name(project, entry.sheet)
                ),
                vec![ObjectRef::Sheet { sheet: entry.sheet }],
            ));
        }
    }

    // 3. Touching bus spines on the same sheet must agree on width and harness.
    for (i, a) in project.buses.iter().enumerate() {
        for b in project.buses.iter().skip(i + 1) {
            if nets::bus::buses_touch_nm(a, b) {
                let sheet = sheet_name(project, a.sheet);
                check_bus_pair(
                    project,
                    BusSide {
                        kind: &a.kind,
                        label: a.label.as_deref(),
                    },
                    BusSide {
                        kind: &b.kind,
                        label: b.label.as_deref(),
                    },
                    &sheet,
                    vec![ObjectRef::Sheet { sheet: a.sheet }],
                    out,
                );
            }
        }
    }

    // 4. Bus labels and bus sheet pins touching a bus spine must agree on width and harness.
    for label in &project.labels {
        let Some(kind) = &label.bus else {
            continue;
        };
        let pos = [label.position.x_nm.get(), label.position.y_nm.get()];
        for b in project.buses.iter().filter(|b| b.sheet == label.sheet) {
            if nets::bus::point_on_bus_nm(pos, b) {
                let sheet = sheet_name(project, label.sheet);
                check_bus_pair(
                    project,
                    BusSide {
                        kind,
                        label: Some(&label.name),
                    },
                    BusSide {
                        kind: &b.kind,
                        label: b.label.as_deref(),
                    },
                    &sheet,
                    vec![ObjectRef::Label { id: label.id }],
                    out,
                );
            }
        }
    }
    for symbol in &project.sheet_symbols {
        for pin in &symbol.pins {
            let Some(kind) = &pin.bus else {
                continue;
            };
            let pos = symbol.pin_position_nm(pin);
            for b in project.buses.iter().filter(|b| b.sheet == symbol.sheet) {
                if nets::bus::point_on_bus_nm(pos, b) {
                    let sheet = sheet_name(project, symbol.sheet);
                    check_bus_pair(
                        project,
                        BusSide {
                            kind,
                            label: Some(&pin.name),
                        },
                        BusSide {
                            kind: &b.kind,
                            label: b.label.as_deref(),
                        },
                        &sheet,
                        vec![ObjectRef::SheetPin { id: pin.id }],
                        out,
                    );
                }
            }
        }
    }

    // 5. Hierarchical bus sheet pins vs child hierarchical bus labels.
    for symbol in &project.sheet_symbols {
        let child_name = sheet_name(project, symbol.child);
        for pin in &symbol.pins {
            let pin_key = port_key(&pin.name, pin.bus.as_ref());
            for label in project.labels.iter().filter(|l| {
                l.sheet == symbol.child
                    && matches!(l.kind, LabelKind::Hierarchical { .. })
                    && port_key(&l.name, l.bus.as_ref()) == pin_key
            }) {
                match (&pin.bus, &label.bus) {
                    (Some(pb), Some(lb)) => {
                        check_bus_pair(
                            project,
                            BusSide {
                                kind: pb,
                                label: Some(&pin.name),
                            },
                            BusSide {
                                kind: lb,
                                label: Some(&label.name),
                            },
                            &format!("sheet pin {} and {child_name}", pin.name),
                            vec![
                                ObjectRef::SheetPin { id: pin.id },
                                ObjectRef::Label { id: label.id },
                            ],
                            out,
                        );
                    }
                    (Some(BusKind::Harness { .. }), None)
                    | (None, Some(BusKind::Harness { .. })) => {
                        out.push(Finding::new(
                            FindingCode::ErcHarnessMismatch,
                            format!(
                                "Harness mismatch between sheet pin {} and label {} on {child_name}.",
                                pin.name, label.name
                            ),
                            vec![
                                ObjectRef::SheetPin { id: pin.id },
                                ObjectRef::Label { id: label.id },
                            ],
                        ));
                    }
                    (Some(BusKind::Vector { .. }), None) | (None, Some(BusKind::Vector { .. })) => {
                        out.push(Finding::new(
                            FindingCode::ErcBusWidthMismatch,
                            format!(
                                "Bus width mismatch between sheet pin {} and label {} on {child_name}.",
                                pin.name, label.name
                            ),
                            vec![
                                ObjectRef::SheetPin { id: pin.id },
                                ObjectRef::Label { id: label.id },
                            ],
                        ));
                    }
                    (None, None) => {}
                }
            }
        }
    }

    // 6. Global bus labels sharing a match key across sheets must agree on width and harness.
    let mut global_buses: BTreeMap<String, Vec<&crate::model::Label>> = BTreeMap::new();
    for label in &project.labels {
        if label.kind.is_global()
            && let Some(kind) = &label.bus
        {
            global_buses
                .entry(kind.match_key())
                .or_default()
                .push(label);
        }
    }
    for group in global_buses.values() {
        let Some((first, rest)) = group.split_first() else {
            continue;
        };
        let Some(first_kind) = &first.bus else {
            continue;
        };
        for other in rest {
            let Some(other_kind) = &other.bus else {
                continue;
            };
            check_bus_pair(
                project,
                BusSide {
                    kind: first_kind,
                    label: Some(&first.name),
                },
                BusSide {
                    kind: other_kind,
                    label: Some(&other.name),
                },
                &format!("global bus {}", first.name),
                vec![
                    ObjectRef::Label { id: first.id },
                    ObjectRef::Label { id: other.id },
                ],
                out,
            );
        }
    }

    // 7. Unconnected bus spines (no entries, no bus labels, no bus sheet pins, no touching buses).
    for b in &project.buses {
        let has_entry = project.bus_entries.iter().any(|e| e.bus == b.id);
        let has_label = project.labels.iter().any(|l| {
            l.sheet == b.sheet
                && l.bus.is_some()
                && nets::bus::point_on_bus_nm([l.position.x_nm.get(), l.position.y_nm.get()], b)
        });
        let has_pin = project.sheet_symbols.iter().any(|s| {
            s.sheet == b.sheet
                && s.pins
                    .iter()
                    .any(|p| p.bus.is_some() && nets::bus::point_on_bus_nm(s.pin_position_nm(p), b))
        });
        let has_touch = project
            .buses
            .iter()
            .any(|o| nets::bus::buses_touch_nm(b, o));
        if !has_entry && !has_label && !has_pin && !has_touch {
            let bus_name = b
                .label
                .as_deref()
                .map_or_else(|| b.kind.display_name(), str::to_owned);
            out.push(Finding::new(
                FindingCode::ErcBusUnconnected,
                format!(
                    "Bus {bus_name} on {} has no connected members.",
                    sheet_name(project, b.sheet)
                ),
                vec![ObjectRef::Sheet { sheet: b.sheet }],
            ));
        }
    }
}

fn conflicts(project: &Project, out: &mut Vec<Finding>) {
    for (net, sources) in nets::name_sources(project) {
        let mut global: BTreeMap<String, &str> = BTreeMap::new();
        let mut local: BTreeMap<_, BTreeMap<String, &str>> = BTreeMap::new();
        for source in &sources {
            let lower = source.name.to_lowercase();
            match source.kind {
                NameKind::Power | NameKind::Global => {
                    global.entry(lower).or_insert(&source.name);
                }
                NameKind::Local => {
                    local
                        .entry(&source.path)
                        .or_default()
                        .entry(lower)
                        .or_insert(&source.name);
                }
                NameKind::Hierarchical => {}
            }
        }
        let mut report = |names: Vec<&str>| {
            let mut objects = vec![ObjectRef::Net { id: net }];
            objects.extend(sources.iter().filter_map(|s| {
                match s.end {
                    WireEnd::Label(l)
                        if names
                            .iter()
                            .any(|n| n.to_lowercase() == s.name.to_lowercase()) =>
                    {
                        Some(ObjectRef::Label { id: l.label })
                    }
                    _ => None,
                }
            }));
            out.push(Finding::new(
                FindingCode::ErcLabelConflict,
                format!(
                    "{}: labels name it {}.",
                    project.net_name(net),
                    names.join(" and ")
                ),
                objects,
            ));
        };
        if global.len() >= 2 {
            report(global.values().copied().collect());
        }
        for names in local.values().filter(|n| n.len() >= 2) {
            report(names.values().copied().collect());
        }
    }
}

/// Nets a ground-style power port names: the reference node, which
/// returns current and is supplied by nothing, so it needs no source.
pub(super) fn grounded(project: &Project) -> BTreeSet<Id> {
    nets::name_sources(project)
        .into_iter()
        .filter(|(_, sources)| {
            sources.iter().any(|s| match s.end {
                WireEnd::Label(l) => matches!(
                    project.label(l.label).map(|l| &l.kind),
                    Some(LabelKind::Power {
                        style: PowerStyle::Ground
                    })
                ),
                _ => false,
            })
        })
        .map(|(net, _)| net)
        .collect()
}

/// Nets a supply-style (`Bar` or `Arrow`) power port names.
pub(super) fn supply_ports(project: &Project) -> BTreeSet<Id> {
    nets::name_sources(project)
        .into_iter()
        .filter(|(_, sources)| {
            sources.iter().any(|s| match s.end {
                WireEnd::Label(l) => matches!(
                    project.label(l.label).map(|l| &l.kind),
                    Some(LabelKind::Power {
                        style: PowerStyle::Bar | PowerStyle::Arrow
                    })
                ),
                _ => false,
            })
        })
        .map(|(net, _)| net)
        .collect()
}

fn power(
    project: &Project,
    resolutions: &BTreeMap<Id, Resolution>,
    network: &crate::instances::ties::Network,
    tie_pins: &BTreeSet<crate::Endpoint>,
    driven_groups: &BTreeSet<Id>,
    out: &mut Vec<Finding>,
) {
    let named_power = power_nets(project);
    let grounded = grounded(project);
    let mut groups: BTreeMap<Id, Vec<&crate::model::Net>> = BTreeMap::new();
    for net in &project.nets {
        groups.entry(network.group(net.id)).or_default().push(net);
    }
    for (group_id, members) in groups {
        if !members.iter().any(|n| named_power.contains(&n.id)) {
            continue;
        }
        if driven_groups.contains(&group_id) || members.iter().any(|n| grounded.contains(&n.id)) {
            continue;
        }
        let mut inputs = 0usize;
        let mut source = false;
        for net in &members {
            for endpoint in &net.terminals {
                if tie_pins.contains(endpoint) {
                    continue;
                }
                let Some(active) = resolutions
                    .get(&endpoint.instance)
                    .and_then(|r| r.active(endpoint.terminal))
                else {
                    continue;
                };
                if active.direction == Direction::PowerInput {
                    inputs += 1;
                }
                source |= super::supplies(active.direction);
            }
        }
        if inputs > 0 && !source {
            let label = members
                .iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ");
            let objects = members
                .iter()
                .map(|n| ObjectRef::Net { id: n.id })
                .collect();
            out.push(Finding::new(
                FindingCode::ErcPowerPortUndriven,
                format!("{label}: power inputs have no source on the net."),
                objects,
            ));
        }
    }
}
