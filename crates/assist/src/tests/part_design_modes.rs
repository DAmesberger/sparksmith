//! Step 2 of the part plugin, the pin modes (P3, `docs/design/decision-engine.md`
//! §7.1): each pin's default function, read off the pin table and held to
//! its page, the reset-state map, the engine and the preview before it is
//! written. Original made-up tables on the EXR-6.
use super::*;

/// The EXR-6's table with a default column: EN and FB can also be SPI0's
/// clock; pin 4 is high impedance at reset.
const DEFAULT_TABLE: &str = "EXR-6 PIN TABLE PIN NAME TYPE DEFAULT 1 IN P - 2 GND P - 3 EN I/O EN 4 NC - Hi-Z 5 OUT O - 6 FB I/O FB";

/// The same table where both EN and FB start as SPI0's clock, one signal
/// on two pins.
const SCK_TABLE: &str = "EXR-6 PIN TABLE PIN NAME TYPE DEFAULT 1 IN P - 2 GND P - 3 EN I/O SCK 4 NC - Hi-Z 5 OUT O - 6 FB I/O SCK";

/// The rows of those tables as the model reads them right: pins 3 and 6
/// each have their own function and SPI0's clock.
fn two_function_rows(id: &str) -> Value {
    let both = |number: &str, name: &str| {
        json!({"number": number, "name": name, "type": "I/O", "functions": [
            {"label": name, "direction": "input"},
            {"label": "SCK", "direction": "input", "peripheral": "SPI0", "role": "SCK"}]})
    };
    says(
        id,
        "pin-table",
        json!({"pins": [
            row("1", "IN", "P", Some("power_input")),
            row("2", "GND", "P", Some("power_input")),
            both("3", "EN"),
            row("4", "NC", "-", None),
            row("5", "OUT", "O", Some("power_output")),
            both("6", "FB"),
        ], "peripherals": [{"label": "SPI0", "kind": "spi",
            "roles": [{"label": "SCK", "capacity": 1}]}]}),
    )
}

/// The model's reading of the default column.
fn defaults(id: &str, rows: &[(&str, &str, &str)]) -> Value {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(number, printed, default)| {
            json!({"number": number, "printed": printed, "default": default})
        })
        .collect();
    says(id, "pin-defaults", json!({"defaults": rows}))
}

/// The defaults' requests to the model, apart from the others.
fn asked(ran: &Ran) -> Vec<&String> {
    ran.modes_sent.iter().collect()
}

/// A decision's answer as (value, method), and its status.
fn answered(ran: &Ran, id: &str) -> Fallible<((String, String), Status)> {
    let decision = ran.outcome.ledger.get(id).ok_or(format!("no {id}"))?;
    let answer = decision.answer.as_ref().ok_or(format!("{id} unanswered"))?;
    Ok(((answer.value.clone(), answer.by.clone()), decision.status))
}

/// The run's summary, as it ended.
fn summary(ran: &Ran) -> String {
    match &ran.outcome.end {
        End::Ended(ended) => ended.summary.clone(),
        other => format!("{other:?}"),
    }
}

/// Pins that were not applied leave the step not reached: one open,
/// unanswered decision that says why, and no request for the defaults.
#[test]
fn pins_that_were_not_applied_leave_the_defaults_not_reached() -> Fallible {
    let wrong = |id: &str| {
        says(
            id,
            "pin-table",
            json!({"pins": [{"number": "1", "name": "IN", "type": "P",
                "functions": [{"label": "IN", "direction": "sideways"}]}]}),
        )
    };
    let ran = pins_run(vec![wrong("p1"), wrong("p2"), wrong("p3")])?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "unread", "{result}");
    let defaults = ran
        .outcome
        .ledger
        .get("pin/defaults")
        .ok_or("no defaults decision")?;
    assert_eq!(defaults.status, Status::Open);
    assert!(defaults.answer.is_none(), "not reached is not answered");
    assert!(
        defaults
            .question
            .ends_with("Not reached: the pins were not read."),
        "{}",
        defaults.question
    );
    assert!(asked(&ran).is_empty(), "the defaults were not asked for");
    Ok(())
}

/// The default column read right: a printed label is the pin's default by
/// rule, a reset phrase the map knows is none whatever the model named,
/// and the defaults are applied to the made part's draft.
#[test]
fn defaults_the_table_prints_are_held_to_the_page_and_applied() -> Fallible {
    let ran = pins_run_on(
        DEFAULT_TABLE,
        vec![
            two_function_rows("p1"),
            defaults(
                "d1",
                &[("3", "EN", "EN"), ("4", "Hi-Z", "NC"), ("6", "FB", "FB")],
            ),
        ],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    assert_eq!(asked(&ran).len(), 1, "{}", ran.record);
    for (pin, value, by) in [
        ("3", "EN", "rule:printed-label"),
        ("4", "none", "rule:reset-state-map"),
        ("6", "FB", "rule:printed-label"),
    ] {
        let ((got, method), status) = answered(&ran, &format!("pin/{pin}/default"))?;
        assert_eq!((got.as_str(), method.as_str()), (value, by), "pin {pin}");
        assert_eq!(status, Status::Settled, "pin {pin}");
    }
    // The run's line now starts with publishing and is cut at 256 bytes,
    // so what the defaults came to is read from the ledger (above) and the
    // pinout they were written into.
    assert!(
        ran.record.contains(
            r#"\"defaults\":[{\"default\":\"EN\",\"row\":\"r3\"},{\"row\":\"r4\"},{\"default\":\"FB\",\"row\":\"r6\"}]"#
        ),
        "the printed defaults are written: {}",
        ran.record
    );
    Ok(())
}

/// A default that is not one of the pin's functions is refused by the
/// engine, which names the pin's functions; the model is told and reads
/// it again.
#[test]
fn a_default_that_is_not_the_pins_goes_back_with_the_engines_words() -> Fallible {
    let ran = pins_run_on(
        DEFAULT_TABLE,
        vec![
            two_function_rows("p1"),
            defaults("d1", &[("3", "EN", "ENABLE"), ("6", "FB", "FB")]),
            defaults("d2", &[("3", "EN", "EN"), ("6", "FB", "FB")]),
        ],
    )?;
    let told = asked(&ran);
    assert_eq!(told.len(), 2, "{}", ran.record);
    assert!(
        told[1].contains("ENABLE is not a function of row r3; its functions are EN, SCK"),
        "{}",
        told[1]
    );
    let ((value, _), status) = answered(&ran, "pin/3/default")?;
    assert_eq!((value.as_str(), status), ("EN", Status::Settled));
    Ok(())
}

/// The P3 case: defaults that break the part's own rules. Both pins start
/// as SPI0's clock, a single signal; the preview of the document with the
/// defaults finds the conflict, the model is told, and nothing is applied
/// until the defaults hold. With every attempt spent the same way, no
/// default is written and the decisions stay open with why.
#[test]
fn a_default_that_breaks_a_rule_is_caught_by_the_preview() -> Fallible {
    let sck = |id: &str| defaults(id, &[("3", "SCK", "SCK"), ("6", "SCK", "SCK")]);
    let ran = pins_run_on(
        SCK_TABLE,
        vec![
            two_function_rows("p1"),
            sck("d1"),
            sck("d2"),
            sck("d3"),
            sck("d4"),
        ],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    let told = asked(&ran);
    assert!(told.len() >= 2, "{}", ran.record);
    assert!(
        told[1].contains("With these defaults the part breaks its own rules"),
        "{}",
        told[1]
    );
    for pin in ["3", "6"] {
        let decision = ran
            .outcome
            .ledger
            .get(&format!("pin/{pin}/default"))
            .ok_or("no default decision")?;
        assert_eq!(decision.status, Status::Open, "pin {pin}: not written");
        // Open, so unanswered: what was read is the candidate, with its
        // page, and the question says why it was not written.
        assert!(decision.answer.is_none(), "{decision:?}");
        assert_eq!(
            decision.candidates.first().map(|c| c.value.as_str()),
            Some("SCK")
        );
        assert!(
            decision
                .question
                .contains("Not written: With these defaults the part breaks its own rules"),
            "{}",
            decision.question
        );
    }
    Ok(())
}
