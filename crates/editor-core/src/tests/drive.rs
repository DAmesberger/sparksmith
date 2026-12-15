//! ERC drive and supply semantics (docs/component-model.md, "ERC"): the
//! drive compatibility of every pair of drivers on a net, from one matrix,
//! and a power net's supply, which only a power output is. A passive pin
//! (a capacitor, a connector contact) next to a power port supplies
//! nothing; a connector that brings power in says so with a power-output
//! terminal.
use super::support::*;
use crate::erc;
use crate::functions::{Direction, Drive, TerminalFunctions};
use crate::ids::FunctionId;
use crate::library::TerminalClass;
use crate::model::{LabelKind, PowerStyle};
use crate::schematic::{SchematicCommand, WireTarget};
use crate::{Engine, Id, ObjectRef, Operation, Result};

fn driver(drive: Drive) -> TerminalClass {
    let mut functions = TerminalFunctions::fixed(FunctionId(0), Direction::Output);
    for f in &mut functions.functions {
        f.drive = drive;
    }
    TerminalClass::Electrical(functions)
}

/// The ERC codes on `net`, sorted.
fn on_net(engine: &Engine, net: Id) -> Vec<String> {
    let mut codes: Vec<String> = erc::checks(engine.project())
        .into_iter()
        .filter(|f| f.objects.contains(&ObjectRef::Net { id: net }))
        .map(|f| f.code.to_string())
        .collect();
    codes.sort();
    codes
}

fn all_codes(engine: &Engine) -> Vec<String> {
    let mut codes: Vec<String> = erc::checks(engine.project())
        .into_iter()
        .map(|f| f.code.to_string())
        .collect();
    codes.sort();
    codes
}

/// Two one-pin parts of `a` and `b`, wired together; their net.
fn pair(a: TerminalClass, b: TerminalClass) -> Result<(Engine, Id)> {
    let mut engine = Engine::default();
    let fa = component(&mut engine, &probe("A", a))?;
    let fb = component(&mut engine, &probe("B", b))?;
    let (u1, _) = place(&mut engine, &fa, "U1", 1, [0.0, 0.0])?;
    let (u2, _) = place(&mut engine, &fb, "U2", 1, [20.0, 0.0])?;
    connect(&mut engine, ep(u1, 1), ep(u2, 1))?;
    let net = net_of(&engine, ep(u1, 1))?;
    Ok((engine, net))
}

#[test]
fn every_pair_of_drives_is_judged_by_one_matrix() -> Result<()> {
    use Drive::{OpenDrain as Od, OpenSource as Os, PushPull as Pp};
    // A push-pull pair fights both ways; a sink against something that
    // drives high (push-pull or open-source) shorts when both are on;
    // open drains wire-AND and open sources wire-OR.
    let expected: [(Drive, Drive, &[&str]); 9] = [
        (Pp, Pp, &["erc.driver_conflict"]),
        (Pp, Od, &["erc.open_drain_contention"]),
        (Od, Pp, &["erc.open_drain_contention"]),
        (Pp, Os, &["erc.open_source_contention"]),
        (Os, Pp, &["erc.open_source_contention"]),
        (Od, Os, &["erc.open_source_contention"]),
        (Os, Od, &["erc.open_source_contention"]),
        (Od, Od, &[]),
        (Os, Os, &[]),
    ];
    for (a, b, codes) in expected {
        let (engine, net) = pair(driver(a), driver(b))?;
        assert_eq!(on_net(&engine, net), codes, "{a:?} with {b:?}");
    }
    Ok(())
}

fn power_port(engine: &mut Engine, name: &str, at: crate::Endpoint) -> Result<()> {
    apply(
        engine,
        Operation::Schematic(SchematicCommand::PlaceLabel {
            sheet: None,
            name: name.into(),
            kind: LabelKind::Power {
                style: PowerStyle::Bar,
            },
            position: pt([0.0, 0.0]),
            rotation: Default::default(),
            attach: Some(WireTarget::from(at)),
        }),
    )
    .map(|_| ())
}

#[test]
fn only_a_power_output_supplies_a_power_net() -> Result<()> {
    // A power input and a passive pin under a +3V3 port: nothing supplies
    // the rail.
    let (mut engine, net) = pair(power_in(), passive())?;
    let load = by_designator(&engine, "U1")?;
    power_port(&mut engine, "+3V3", ep(load, 1))?;
    assert_eq!(on_net(&engine, net), ["erc.power_port_undriven"]);
    // A regulator's power output does.
    let f = component(&mut engine, &probe("Regulator", power_out()))?;
    let (u3, _) = place(&mut engine, &f, "U3", 1, [0.0, -20.0])?;
    connect(&mut engine, ep(u3, 1), ep(load, 1))?;
    assert!(on_net(&engine, net).is_empty(), "{:?}", all_codes(&engine));

    // Without a port, a power input beside a passive pin is unsupplied too.
    let (engine, _) = pair(power_in(), passive())?;
    assert_eq!(all_codes(&engine), ["erc.undriven_power_input"]);

    // A ground port names the reference node, which nothing supplies: the
    // power inputs' ground pins need no source.
    let (mut engine, net) = pair(power_in(), passive())?;
    let load = by_designator(&engine, "U1")?;
    apply(
        &mut engine,
        Operation::Schematic(SchematicCommand::PlaceLabel {
            sheet: None,
            name: "GND".into(),
            kind: LabelKind::Power {
                style: PowerStyle::Ground,
            },
            position: pt([0.0, 0.0]),
            rotation: Default::default(),
            attach: Some(WireTarget::from(ep(load, 1))),
        }),
    )?;
    assert!(on_net(&engine, net).is_empty(), "{:?}", all_codes(&engine));

    // Decoupling alone, two passive pins under a port, has no power input
    // to supply and no finding.
    let (mut engine, net) = pair(passive(), passive())?;
    let cap = by_designator(&engine, "U1")?;
    power_port(&mut engine, "+3V3", ep(cap, 1))?;
    assert!(on_net(&engine, net).is_empty());
    Ok(())
}

/// Review §12: power sourcing is judged by the same matrix as logic drive.
/// Two power outputs on one net fight (a parallel supply is a deliberate
/// waiver, so the finding may be waived), a logic output against a rail
/// fights as against a push-pull driver, and an input strapped to a rail
/// (an enable) is driven.
#[test]
fn power_outputs_are_drivers_in_the_one_matrix() -> Result<()> {
    use Drive::{OpenDrain as Od, OpenSource as Os, PushPull as Pp};
    let (engine, net) = pair(power_out(), power_out())?;
    assert_eq!(on_net(&engine, net), ["erc.power_output_conflict"]);
    assert!(crate::issues::can_waive("erc.power_output_conflict"));
    let expected: [(Drive, &str); 3] = [
        (Pp, "erc.driver_conflict"),
        (Od, "erc.open_drain_contention"),
        (Os, "erc.open_source_contention"),
    ];
    for (drive, code) in expected {
        let (engine, net) = pair(power_out(), driver(drive))?;
        assert_eq!(on_net(&engine, net), [code], "a rail against {drive:?}");
    }
    let (engine, net) = pair(input(), power_out())?;
    assert!(on_net(&engine, net).is_empty(), "{:?}", all_codes(&engine));
    // Inputs alone are still undriven.
    let (engine, net) = pair(input(), input())?;
    assert_eq!(on_net(&engine, net), ["erc.input_only_net"]);
    Ok(())
}

/// One part's power outputs on one net (a USB receptacle's paired VBUS
/// contacts, a load switch's VOUT pins) are one supply, not a fight.
#[test]
fn one_parts_power_outputs_are_one_supply() -> Result<()> {
    let mut engine = Engine::default();
    let f = component(
        &mut engine,
        &Spec {
            name: "Receptacle",
            terminals: vec![(1, "VBUS", power_out()), (2, "VBUS", power_out())],
            units: vec![(1, "A", vec![(1, [-5.0, 0.0]), (2, [5.0, 0.0])])],
            package: vec![(1, "1"), (2, "2")],
            mapping: vec![(1, 1), (2, 2)],
            physical: false,
        },
    )?;
    let (j1, _) = place(&mut engine, &f, "J1", 1, [0.0, 0.0])?;
    let (j2, _) = place(&mut engine, &f, "J2", 1, [0.0, 30.0])?;
    connect(&mut engine, ep(j1, 1), ep(j1, 2))?;
    let net = net_of(&engine, ep(j1, 1))?;
    assert!(on_net(&engine, net).is_empty(), "{:?}", all_codes(&engine));
    // A second part's supply on it is two.
    connect(&mut engine, ep(j2, 1), ep(j1, 1))?;
    assert_eq!(on_net(&engine, net), ["erc.power_output_conflict"]);
    Ok(())
}

fn ground_port(engine: &mut Engine, name: &str, at: crate::Endpoint) -> Result<()> {
    apply(
        engine,
        Operation::Schematic(SchematicCommand::PlaceLabel {
            sheet: None,
            name: name.into(),
            kind: LabelKind::Power {
                style: PowerStyle::Ground,
            },
            position: pt([0.0, 0.0]),
            rotation: Default::default(),
            attach: Some(WireTarget::from(at)),
        }),
    )
    .map(|_| ())
}

fn tristate_with_oe(control: u32, polarity: crate::functions::EnablePolarity) -> TerminalClass {
    let mut functions = TerminalFunctions::fixed(FunctionId(0), Direction::Output);
    for f in &mut functions.functions {
        f.signal = crate::functions::SignalKind::Digital;
        f.drive = Drive::TriState;
        f.output_enable = Some(crate::functions::OutputEnable {
            control: crate::ids::TerminalId(control),
            polarity,
        });
    }
    TerminalClass::Electrical(functions)
}

fn sn74hc595_spec() -> Spec<'static> {
    use crate::functions::EnablePolarity;
    // Terminals:
    // 1..=8: QA..=QH (TriState, controlled by OE# = terminal 10, ActiveLow)
    // 9: QH' (PushPull, output_enable: None)
    // 10: OE# (Input)
    let mut terminals = Vec::new();
    let mut pins = Vec::new();
    let mut package = Vec::new();
    let mut mapping = Vec::new();
    let q_pins = [
        ("QA", "1"),
        ("QB", "2"),
        ("QC", "3"),
        ("QD", "4"),
        ("QE", "5"),
        ("QF", "6"),
        ("QG", "7"),
        ("QH", "8"),
    ];
    for (idx, (name, num)) in q_pins.into_iter().enumerate() {
        let id = (idx as u32) + 1;
        terminals.push((id, name, tristate_with_oe(10, EnablePolarity::ActiveLow)));
        pins.push((id, [10.0, (idx as f64) * 5.0]));
        package.push((id, num));
        mapping.push((id, id));
    }
    terminals.push((9, "QH'", driver(Drive::PushPull)));
    pins.push((9, [10.0, 40.0]));
    package.push((9, "9"));
    mapping.push((9, 9));

    terminals.push((10, "OE#", input()));
    pins.push((10, [-10.0, 0.0]));
    package.push((10, "10"));
    mapping.push((10, 10));

    Spec {
        name: "SN74HC595",
        terminals,
        units: vec![(1, "A", pins)],
        package,
        mapping,
        physical: false,
    }
}

#[test]
fn tristate_and_unspecified_matrix_entries_work_as_specified() -> Result<()> {
    use Drive::{
        OpenDrain as Od, OpenSource as Os, PushPull as Pp, TriState as Ts, Unspecified as Unspec,
    };
    let expected: [(Drive, Drive, &[&str]); 11] = [
        (Ts, Ts, &[]),
        (Ts, Pp, &["erc.driver_conflict"]),
        (Pp, Ts, &["erc.driver_conflict"]),
        (Ts, Od, &["erc.open_drain_contention"]),
        (Ts, Os, &["erc.open_source_contention"]),
        (Unspec, Pp, &["erc.driver_conflict"]),
        (Pp, Unspec, &["erc.driver_conflict"]),
        (Unspec, Unspec, &["erc.driver_conflict"]),
        (Unspec, Ts, &["erc.driver_conflict"]),
        (Unspec, Od, &["erc.open_drain_contention"]),
        (Unspec, Os, &["erc.open_source_contention"]),
    ];
    for (a, b, codes) in expected {
        let (engine, net) = pair(driver(a), driver(b))?;
        assert_eq!(on_net(&engine, net), codes, "{a:?} with {b:?}");
    }
    // Both TriState and Unspecified conflict with a supply rail (PowerOutput).
    for drive in [Ts, Unspec] {
        let (engine, net) = pair(power_out(), driver(drive))?;
        assert_eq!(on_net(&engine, net), ["erc.driver_conflict"], "{drive:?}");
    }
    // Unspecified counts as a driver so it does not trigger false erc.input_only_net.
    let (engine, net) = pair(driver(Unspec), input())?;
    assert!(on_net(&engine, net).is_empty(), "{:?}", all_codes(&engine));
    Ok(())
}

#[test]
fn sn74hc595_conditional_output_enable_erc_scenarios() -> Result<()> {
    // 1. OE# tied to VCC (disabled): two QA tied together OR QA tied to a PushPull driver
    //    produces 0 ErcDriverConflict, while QH' tied to PushPull STILL flags ErcDriverConflict.
    {
        let mut engine = Engine::default();
        let sr = component(&mut engine, &sn74hc595_spec())?;
        let pp = component(&mut engine, &probe("PP", driver(Drive::PushPull)))?;
        let (u1, _) = place(&mut engine, &sr, "U1", 1, [0.0, 0.0])?;
        let (u2, _) = place(&mut engine, &sr, "U2", 1, [40.0, 0.0])?;
        let (u3, _) = place(&mut engine, &pp, "U3", 1, [80.0, 0.0])?;
        let (u4, _) = place(&mut engine, &pp, "U4", 1, [80.0, 40.0])?;

        power_port(&mut engine, "VCC", ep(u1, 10))?;
        power_port(&mut engine, "VCC", ep(u2, 10))?;
        // QA of U1 and U2 tied together
        connect(&mut engine, ep(u1, 1), ep(u2, 1))?;
        let qa_net = net_of(&engine, ep(u1, 1))?;
        assert!(
            on_net(&engine, qa_net).is_empty(),
            "disabled QA+QA should not conflict: {:?}",
            on_net(&engine, qa_net)
        );
        // QB of U1 (disabled) tied to PushPull driver U3
        connect(&mut engine, ep(u1, 2), ep(u3, 1))?;
        let qb_net = net_of(&engine, ep(u1, 2))?;
        assert!(
            on_net(&engine, qb_net).is_empty(),
            "disabled QB+PushPull should not conflict: {:?}",
            on_net(&engine, qb_net)
        );
        // QH' of U1 (always PushPull, output_enable: None) tied to PushPull driver U4
        connect(&mut engine, ep(u1, 9), ep(u4, 1))?;
        let qhp_net = net_of(&engine, ep(u1, 9))?;
        assert_eq!(on_net(&engine, qhp_net), ["erc.driver_conflict"]);
    }

    // 2. OE# tied to GND (enabled): QA promotes to PushPull -> two QA tied together flags ErcDriverConflict.
    {
        let mut engine = Engine::default();
        let sr = component(&mut engine, &sn74hc595_spec())?;
        let (u1, _) = place(&mut engine, &sr, "U1", 1, [0.0, 0.0])?;
        let (u2, _) = place(&mut engine, &sr, "U2", 1, [40.0, 0.0])?;
        ground_port(&mut engine, "GND", ep(u1, 10))?;
        ground_port(&mut engine, "GND", ep(u2, 10))?;
        connect(&mut engine, ep(u1, 1), ep(u2, 1))?;
        let qa_net = net_of(&engine, ep(u1, 1))?;
        assert_eq!(on_net(&engine, qa_net), ["erc.driver_conflict"]);
    }

    // 3. OE# driven by an MCU GPIO (dynamic): two QA sharing a bus produces 0 conflict,
    //    while QA tied to a PushPull driver or power rail flags ErcDriverConflict.
    {
        let mut engine = Engine::default();
        let sr = component(&mut engine, &sn74hc595_spec())?;
        let gpio = component(&mut engine, &probe("MCU_GPIO", driver(Drive::PushPull)))?;
        let pp = component(&mut engine, &probe("PP", driver(Drive::PushPull)))?;
        let reg = component(&mut engine, &probe("REG", power_out()))?;
        let (u1, _) = place(&mut engine, &sr, "U1", 1, [0.0, 0.0])?;
        let (u2, _) = place(&mut engine, &sr, "U2", 1, [40.0, 0.0])?;
        let (mcu1, _) = place(&mut engine, &gpio, "U3", 1, [-30.0, 0.0])?;
        let (mcu2, _) = place(&mut engine, &gpio, "U4", 1, [-30.0, 20.0])?;
        let (drv, _) = place(&mut engine, &pp, "U5", 1, [80.0, 0.0])?;
        let (sup, _) = place(&mut engine, &reg, "U6", 1, [80.0, 30.0])?;

        connect(&mut engine, ep(mcu1, 1), ep(u1, 10))?;
        connect(&mut engine, ep(mcu2, 1), ep(u2, 10))?;

        // Shared tri-state bus: QA + QA -> 0 conflict.
        connect(&mut engine, ep(u1, 1), ep(u2, 1))?;
        let bus_net = net_of(&engine, ep(u1, 1))?;
        assert!(
            on_net(&engine, bus_net).is_empty(),
            "dynamic TriState+TriState should share cleanly: {:?}",
            on_net(&engine, bus_net)
        );

        // Dynamic TriState QB tied to PushPull -> ErcDriverConflict.
        connect(&mut engine, ep(u1, 2), ep(drv, 1))?;
        let pp_net = net_of(&engine, ep(u1, 2))?;
        assert_eq!(on_net(&engine, pp_net), ["erc.driver_conflict"]);

        // Dynamic TriState QC tied to PowerOutput supply rail -> ErcDriverConflict.
        connect(&mut engine, ep(u1, 3), ep(sup, 1))?;
        let sup_net = net_of(&engine, ep(u1, 3))?;
        assert_eq!(on_net(&engine, sup_net), ["erc.driver_conflict"]);
    }

    // 4. OE# left floating: emits ErcFloatingOutputEnable warning naming designator,
    //    output terminal, and floating enable control terminal.
    {
        let mut engine = Engine::default();
        let sr = component(&mut engine, &sn74hc595_spec())?;
        let load = component(&mut engine, &probe("LOAD", input()))?;
        let (u1, _) = place(&mut engine, &sr, "U1", 1, [0.0, 0.0])?;
        let (u2, _) = place(&mut engine, &load, "U2", 1, [40.0, 0.0])?;
        connect(&mut engine, ep(u1, 1), ep(u2, 1))?;
        let findings = erc::checks(engine.project());
        let floating: Vec<_> = findings
            .iter()
            .filter(|f| f.code == crate::diagnostics::FindingCode::ErcFloatingOutputEnable)
            .collect();
        assert_eq!(floating.len(), 1, "{findings:?}");
        assert_eq!(floating[0].blocks, None);
        assert_eq!(
            floating[0].code.severity(),
            crate::diagnostics::Severity::Warning
        );
        assert!(
            floating[0].message.contains("U1")
                && floating[0].message.contains("QA")
                && floating[0].message.contains("OE#"),
            "{}",
            floating[0].message
        );
    }

    // 5. ActiveHigh polarity symmetry: GND disables (High-Z), VCC enables (PushPull).
    {
        use crate::functions::EnablePolarity;
        let active_high_spec = Spec {
            name: "BUF_AH",
            terminals: vec![
                (1, "Y", tristate_with_oe(2, EnablePolarity::ActiveHigh)),
                (2, "OE", input()),
            ],
            units: vec![(1, "A", vec![(1, [5.0, 0.0]), (2, [-5.0, 0.0])])],
            package: vec![(1, "1"), (2, "2")],
            mapping: vec![(1, 1), (2, 2)],
            physical: false,
        };
        let mut engine = Engine::default();
        let buf = component(&mut engine, &active_high_spec)?;
        let pp = component(&mut engine, &probe("PP", driver(Drive::PushPull)))?;
        let (u1, _) = place(&mut engine, &buf, "U1", 1, [0.0, 0.0])?;
        let (u2, _) = place(&mut engine, &pp, "U2", 1, [30.0, 0.0])?;
        ground_port(&mut engine, "GND", ep(u1, 2))?;
        connect(&mut engine, ep(u1, 1), ep(u2, 1))?;
        let net = net_of(&engine, ep(u1, 1))?;
        assert!(
            on_net(&engine, net).is_empty(),
            "{:?}",
            on_net(&engine, net)
        );

        // Now tie OE to VCC -> enabled -> PushPull conflict with another ActiveHigh enabled buffer.
        let mut engine = Engine::default();
        let buf = component(&mut engine, &active_high_spec)?;
        let (u1, _) = place(&mut engine, &buf, "U1", 1, [0.0, 0.0])?;
        let (u2, _) = place(&mut engine, &buf, "U2", 1, [30.0, 0.0])?;
        power_port(&mut engine, "VCC", ep(u1, 2))?;
        power_port(&mut engine, "VCC", ep(u2, 2))?;
        connect(&mut engine, ep(u1, 1), ep(u2, 1))?;
        let net = net_of(&engine, ep(u1, 1))?;
        assert_eq!(on_net(&engine, net), ["erc.driver_conflict"]);
    }

    Ok(())
}

#[test]
fn ne555_open_drain_discharge_pins_share_net_cleanly() -> Result<()> {
    let ne555_spec = Spec {
        name: "NE555",
        terminals: vec![
            (1, "DISCH", driver(Drive::OpenDrain)),
            (2, "OUT", driver(Drive::PushPull)),
        ],
        units: vec![(1, "A", vec![(1, [5.0, 0.0]), (2, [5.0, 5.0])])],
        package: vec![(1, "7"), (2, "3")],
        mapping: vec![(1, 1), (2, 2)],
        physical: false,
    };
    let mut engine = Engine::default();
    let timer = component(&mut engine, &ne555_spec)?;
    let (u1, _) = place(&mut engine, &timer, "U1", 1, [0.0, 0.0])?;
    let (u2, _) = place(&mut engine, &timer, "U2", 1, [30.0, 0.0])?;
    connect(&mut engine, ep(u1, 1), ep(u2, 1))?;
    let disch_net = net_of(&engine, ep(u1, 1))?;
    assert!(
        on_net(&engine, disch_net).is_empty(),
        "two NE555 DISCH open-drain pins should wire-AND cleanly: {:?}",
        on_net(&engine, disch_net)
    );
    Ok(())
}

#[test]
fn unspecified_drive_output_is_publishable_with_warning_while_input_blocks() -> Result<()> {
    // Output + Drive::Unspecified publishes cleanly (component() helper publishes).
    let mut engine = Engine::default();
    let _published = component(
        &mut engine,
        &probe("UNSPEC_OUT", driver(Drive::Unspecified)),
    )?;

    // Input + Drive::Unspecified cannot publish (blocked by function.combination).
    let mut bad_fn = TerminalFunctions::fixed(FunctionId(0), Direction::Input);
    for f in &mut bad_fn.functions {
        f.drive = Drive::Unspecified;
    }
    let err = component(
        &mut engine,
        &probe("BAD_IN", TerminalClass::Electrical(bad_fn)),
    );
    assert!(
        err.is_err(),
        "Input + Drive::Unspecified must block publish"
    );
    Ok(())
}
