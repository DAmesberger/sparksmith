//! Step 3 of the part plugin, the device modes (P3b,
//! `docs/design/decision-engine.md` §7.1): the modes the datasheet
//! describes, each pin's state in each held to its page, a tied state the
//! pin table does not list added to the pin as a function, and the pin
//! rules' strapping and debug rules made from these decisions alone.
//! Original made-up tables on the EXR-6.
use super::*;

/// The EXR-6 with IO0 in place of EN: a GPIO that also carries the debug
/// clock TCK.
const IO0_TABLE: &str = "EXR-6 PIN TABLE PIN NAME TYPE DEFAULT 1 IN P - 2 GND P - 3 IO0 I/O TCK 4 NC - - 5 OUT O - 6 FB I -";

/// The page that describes the modes: IO0's level at reset selects the
/// boot mode; in the debug mode it carries TCK.
const MODES_PAGE: &str = "BOOT MODES MODE IO0 DOWNLOAD BOOT LOW SPI BOOT HIGH. \
     IO0 LOW AT RESET SELECTS DOWNLOAD BOOT. IO0 HIGH AT RESET SELECTS SPI BOOT. \
     JTAG DEBUG IO0 CARRIES TCK IN JTAG MODE.";

/// The rows as read: IO0 a GPIO with the debug clock.
fn io0_rows(id: &str) -> Value {
    pins_with(id, |rows| {
        rows[2] = json!({"number": "3", "name": "IO0", "type": "I/O", "functions": [
            {"label": "IO0", "direction": "bidirectional"},
            {"label": "TCK", "direction": "input"},
        ]});
    })
}

fn modes(id: &str, rows: Value) -> Value {
    says(id, "device-modes", json!({ "modes": rows }))
}

fn download_low() -> Value {
    json!({"mode": "Download Boot", "kind": "strapping", "pin": "IO0", "state": "low",
           "quote": "IO0 LOW AT RESET SELECTS DOWNLOAD BOOT", "page": 4})
}

fn jtag_tck() -> Value {
    json!({"mode": "JTAG", "kind": "debug", "pin": "IO0", "state": "TCK",
           "quote": "IO0 CARRIES TCK IN JTAG MODE", "page": 4})
}

/// A run on a four-page EXR-6 datasheet whose fourth page describes the
/// modes, found with the other pages.
fn modes_run(answers: Vec<Value>) -> Fallible<(Ran, Session)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &words(IO0_TABLE, "PIN 1 IN PIN 2 GND PIN 3 IO0 "),
            &words(
                "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                "ORDERING INFORMATION EXR-6DBVR SOT-23-6 TAPE AND REEL",
                "ORDERABLE PART NUMBERS ",
            ),
            &words(MODES_PAGE, "DEVICE MODES "),
        ]),
    )?;
    let mut replies = vec![
        says(
            "a1",
            "find-pages",
            json!({"document": "exr6.pdf", "pin_table": 1, "drawing": 2, "ordering": 3,
                   "modes": [4]}),
        ),
        package("a2", "SOT-23-6"),
        values("a3", 0.95),
        io0_rows("p1"),
    ];
    replies.extend(answers);
    let mut session = profiled_session();
    let ran = run_as(
        &bundle()?,
        Chooser::default(),
        path.to_string_lossy().into_owned(),
        "Exemplar EXR-6DBVR",
        replies,
        &mut session,
    )?;
    Ok((ran, session))
}

/// A stage's (status, reason) in the run's result.
fn stage(ran: &Ran, name: &str) -> Fallible<(String, String)> {
    let (_, result) = result(&ran.outcome)?;
    let found = result["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["stage"] == name)
        .ok_or(format!("no {name} stage in {result}"))?;
    Ok((
        found["status"].as_str().unwrap_or_default().to_owned(),
        found["reason"].as_str().unwrap_or_default().to_owned(),
    ))
}

/// The made component's functions of the terminal named `pin`, by label,
/// and its default's label.
fn functions_of(session: &Session, pin: &str) -> (Vec<String>, Option<String>) {
    let engine = session.engine();
    let library = &engine.project().library;
    let Some(component) = library.components.first().map(|c| c.id) else {
        return (Vec::new(), None);
    };
    let drafted = engine.drafts().get(component).map(|d| d.definition.clone());
    let latest = || {
        library
            .latest_components()
            .into_iter()
            .find(|p| p.id == component)
            .map(|p| sparksmith_core::library::Definition::Component(p.definition.clone()))
    };
    let Some(sparksmith_core::library::Definition::Component(c)) = drafted.or_else(latest) else {
        return (Vec::new(), None);
    };
    let Some(functions) = c
        .terminals
        .iter()
        .find(|t| t.name == pin)
        .and_then(|t| t.functions())
    else {
        return (Vec::new(), None);
    };
    let labels = functions
        .functions
        .iter()
        .map(|f| f.label.clone())
        .collect();
    let default = functions
        .design_default
        .and_then(|d| functions.function(d))
        .map(|f| f.label.clone());
    (labels, default)
}

/// The boot-mode table's tied state is not in the pin table: it is held to
/// the modes page and added to IO0 as a function of its own; the decision
/// cites page 4. The pin rules take their strapping rule from that
/// decision and nowhere else: the rule cites page 4, and the rules
/// request offers the model no strapping or debug template.
#[test]
fn a_tied_state_is_added_held_to_its_page_and_gives_the_strapping_rule() -> Fallible {
    let (ran, session) = modes_run(vec![modes("m1", json!([download_low()]))])?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    assert_eq!(ran.devices_sent.len(), 1, "{}", ran.record);
    let decision = ran
        .outcome
        .ledger
        .get("pin/IO0/mode/download_boot")
        .ok_or("no mode decision")?;
    assert_eq!(decision.status, Status::Settled, "{}", ran.record);
    let answer = decision.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(
        (answer.value.as_str(), answer.by.as_str()),
        ("low", "model")
    );
    let evidence = &decision.candidates[0].evidence[0];
    assert_eq!(
        (evidence.page, evidence.quote.as_str()),
        (4, "IO0 LOW AT RESET SELECTS DOWNLOAD BOOT")
    );
    assert_eq!(
        stage(&ran, "modes")?,
        (
            "done".into(),
            "1 pin state(s) read; 1 tied state(s) added as functions.".into()
        )
    );
    // IO0's table prints no default: it has none, the tied state beside
    // its functions.
    assert_eq!(
        functions_of(&session, "IO0"),
        (vec!["IO0".to_string(), "TCK".into(), "low".into()], None)
    );
    // The strapping rule is the mode decision's, on its page.
    let rule = ran
        .outcome
        .ledger
        .get("rules/strapping_IO0")
        .ok_or_else(|| format!("no strapping rule\n{}", ran.record))?;
    assert_eq!(rule.status, Status::Settled, "{}", ran.record);
    let why = &rule.answer.as_ref().ok_or("unanswered")?.why;
    assert!(
        why.starts_with("From pin/IO0/mode/download_boot, page 4: IO0 LOW AT RESET"),
        "{why}"
    );
    // P4's own request offers the other templates only.
    assert_eq!(ran.rules_sent.len(), 1, "{}", ran.record);
    let offered = &ran.rules_sent[0];
    assert!(offered.contains("usb: 2 pin(s)"), "{offered}");
    for kind in ["strapping:", "debug:"] {
        assert!(!offered.contains(kind), "{kind} offered: {offered}");
    }
    Ok(())
}

/// A strapping row the model gives as a P4 rule is not a template the
/// rules stage offers: it goes back naming those it does.
#[test]
fn a_strapping_rule_read_by_the_pin_rules_goes_back() -> Fallible {
    let strapping = json!({"template": "strapping", "pins": ["IO0"], "functions": ["IO0"],
        "trigger": "TCK", "message": "IO0 selects the boot mode.",
        "quote": "IO0 LOW AT RESET SELECTS DOWNLOAD BOOT", "page": 4});
    let (ran, _) = modes_run(vec![
        modes("m1", json!([])),
        says("r1", "pin-rules", json!({"rules": [strapping]})),
        says("r2", "pin-rules", json!({"rules": []})),
    ])?;
    assert_eq!(ran.rules_sent.len(), 2, "{}", ran.record);
    assert!(
        ran.rules_sent[1].contains(
            "\\\"strapping\\\" is not a template; give one of exclusion, requirement, reserved, usb."
        ),
        "{}",
        ran.rules_sent[1]
    );
    assert!(ran.outcome.ledger.get("rules/strapping_IO0").is_none());
    Ok(())
}

/// A row whose quote the modes page does not print goes back with why;
/// the next reading, as printed, is held and written.
#[test]
fn a_mode_row_not_on_its_page_goes_back() -> Fallible {
    let mut wrong = download_low();
    wrong["quote"] = json!("IO0 PULLED LOW SELECTS DOWNLOAD BOOT");
    let (ran, _) = modes_run(vec![
        modes("m1", json!([wrong])),
        modes("m2", json!([download_low()])),
    ])?;
    assert_eq!(ran.devices_sent.len(), 2, "{}", ran.record);
    assert!(
        ran.devices_sent[1].contains("IO0 in Download Boot: the quote is not printed on page 4."),
        "{}",
        ran.devices_sent[1]
    );
    let decision = ran
        .outcome
        .ledger
        .get("pin/IO0/mode/download_boot")
        .ok_or("no mode decision")?;
    assert_eq!(decision.status, Status::Settled, "{}", ran.record);
    Ok(())
}

/// A debug row whose function is the pin's default gives a debug rule that
/// fires only when another function takes the pin, and a strapping row on
/// a pin with a default keeps the default, set off by the tied state: with
/// nothing selected neither warns (the 24 November mistake was a warning
/// on every design). Both cite the modes page.
#[test]
fn rules_from_the_modes_name_the_pins_default() -> Fallible {
    let (ran, _) = modes_run(vec![
        says(
            "d1",
            "pin-defaults",
            json!({"defaults": [{"number": "3", "printed": "TCK", "default": "TCK"}]}),
        ),
        modes("m1", json!([download_low(), jtag_tck()])),
    ])?;
    let rule = |id: &str| -> Fallible<String> {
        let decision = ran
            .outcome
            .ledger
            .get(id)
            .ok_or_else(|| format!("no {id}\n{}", ran.record))?;
        assert_eq!(decision.status, Status::Settled, "{id}\n{}", ran.record);
        Ok(decision.answer.as_ref().ok_or("unanswered")?.value.clone())
    };
    let strapping = rule("rules/strapping_IO0")?;
    assert!(
        strapping.contains("f != \"TCK\""),
        "keeps the default: {strapping}"
    );
    let debug = rule("rules/debug_IO0")?;
    assert!(debug.contains("active(\"IO0\", \"TCK\")"), "{debug}");
    assert_eq!(stage(&ran, "rules")?.0, "done", "{}", ran.record);
    Ok(())
}

/// Pages that describe no mode: "none stated", the model's word for it,
/// and nothing added; the rules stage goes on.
#[test]
fn no_mode_text_gives_none_stated() -> Fallible {
    let (ran, session) = modes_run(vec![modes("m1", json!([]))])?;
    let decision = ran
        .outcome
        .ledger
        .get("pin/modes")
        .ok_or("no modes decision")?;
    let answer = decision.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(
        (answer.value.as_str(), answer.by.as_str(), decision.status),
        ("none stated", "model", Status::Unverified)
    );
    assert_eq!(
        stage(&ran, "modes")?,
        ("done".into(), "The datasheet states no device mode.".into())
    );
    // No mode, nothing added; and no default where the table prints none.
    assert_eq!(
        functions_of(&session, "IO0"),
        (vec!["IO0".to_string(), "TCK".into()], None)
    );
    assert_eq!(stage(&ran, "rules")?.0, "done", "{}", ran.record);
    Ok(())
}
