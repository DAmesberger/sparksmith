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
    json!({"mode": "Download Boot", "kind": "strapping", "pin": "IO0", "state": "low", "printed": "LOW",
           "quote": "IO0 LOW AT RESET SELECTS DOWNLOAD BOOT", "page": 4})
}

fn jtag_tck() -> Value {
    json!({"mode": "JTAG", "kind": "debug", "pin": "IO0", "state": "TCK", "printed": "TCK",
           "quote": "IO0 CARRIES TCK IN JTAG MODE", "page": 4})
}

/// A run on a four-page EXR-6 datasheet whose fourth page describes the
/// modes, found with the other pages.
fn modes_run(answers: Vec<Value>) -> Fallible<(Ran, Session)> {
    modes_run_on(IO0_TABLE, MODES_PAGE, io0_rows("p1"), answers)
}

/// [`modes_run`] on its own pin table, modes page and rows as read.
fn modes_run_on(
    table: &str,
    modes_page: &str,
    rows: Value,
    answers: Vec<Value>,
) -> Fallible<(Ran, Session)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &words(table, "PIN 1 IN PIN 2 GND PIN 3 IO0 "),
            &words(
                "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                "ORDERING INFORMATION EXR-6DBVR SOT-23-6 TAPE AND REEL",
                "ORDERABLE PART NUMBERS ",
            ),
            &words(modes_page, "DEVICE MODES "),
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
        rows,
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

/// The boot mode's level for IO0 is held to the modes page; the decision
/// is the level, `low`, and cites page 4. A level is not a function: IO0
/// keeps the functions the pin table gives it. The pin rules take their
/// strapping rule from that decision and nowhere else: the rule cites page
/// 4 and, IO0 having no default, any of its functions sets it off; the
/// rules request offers the model no strapping or debug template.
#[test]
fn a_level_is_held_to_its_page_adds_no_function_and_gives_the_strapping_rule() -> Fallible {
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
        ("done".into(), "1 pin state(s) read.".into())
    );
    // IO0's table prints no default: it has none, and no function was
    // added for the level.
    assert_eq!(
        functions_of(&session, "IO0"),
        (vec!["IO0".to_string(), "TCK".into()], None)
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
    let script = &rule.answer.as_ref().ok_or("unanswered")?.value;
    assert!(script.contains("f != \"\" && f != \"\""), "{script}");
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
        ran.devices_sent[1]
            .contains("IO0 in Download Boot: the quote is not printed on page 4 as given."),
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

/// The ESP32-S31's boot modes are on pages of their own (18 to 22), in
/// tables whose column names the pin by its function (GPIO36, MTDO), not by
/// its pin-table name (IO36, IO54); a row of such a table does not name the
/// pin at all. Made up: IO0, whose function is GPIO0, in a boot-mode table
/// on page 4 under a "GPIO0" column, and in a JTAG sentence that calls it
/// GPIO0. A quote naming the pin by its function is held as before; a
/// table row held only by its page naming the pin is written, but left
/// unverified for the person. Before, both were refused and left open.
#[test]
fn a_mode_named_by_the_pins_function_or_its_tables_column_is_held() -> Fallible {
    let table = "EXR-6 PIN TABLE PIN NAME TYPE FUNCTIONS 1 IN P - 2 GND P - 3 IO0 I/O GPIO0, TCK 4 NC - - 5 OUT O - 6 FB I -";
    let page = "BOOT MODE TABLE BOOT MODE GPIO0 SPI BOOT 1 DOWNLOAD BOOT 0. \
        JTAG DEBUG GPIO0 CARRIES TCK IN JTAG MODE.";
    let rows = pins_with("p1", |rows| {
        rows[2] = json!({"number": "3", "name": "IO0", "type": "I/O", "functions": [
            {"label": "GPIO0", "direction": "bidirectional"},
            {"label": "TCK", "direction": "input"},
        ]});
    });
    let download = json!({"mode": "Download Boot", "kind": "strapping", "pin": "IO0",
        "state": "low", "printed": "0", "quote": "DOWNLOAD BOOT 0", "page": 4});
    let jtag = json!({"mode": "JTAG", "kind": "debug", "pin": "IO0", "state": "TCK", "printed": "TCK",
        "quote": "GPIO0 CARRIES TCK IN JTAG MODE", "page": 4});
    let (ran, _) = modes_run_on(
        table,
        page,
        rows,
        vec![modes("m1", json!([download, jtag]))],
    )?;
    // Both written; none refused back to the model.
    assert_eq!(ran.devices_sent.len(), 1, "{}", ran.record);
    let jtag = ran
        .outcome
        .ledger
        .get("pin/IO0/mode/jtag")
        .ok_or_else(|| format!("no JTAG decision\n{}", ran.record))?;
    assert_eq!(jtag.status, Status::Settled, "{}", ran.record);
    let boot = ran
        .outcome
        .ledger
        .get("pin/IO0/mode/download_boot")
        .ok_or_else(|| format!("no boot decision\n{}", ran.record))?;
    assert_eq!(boot.status, Status::Unverified, "{}", ran.record);
    let answer = boot.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(answer.value, "low");
    assert!(
        answer
            .verified
            .iter()
            .any(|v| v.by == "pin-in-quote" && !v.ok && v.note.contains("its page does")),
        "{:?}",
        answer.verified
    );
    Ok(())
}

/// A JTAG row as two passages, each printed on page 4 though not side by
/// side: the heading that names the mode and the sentence that names the
/// pin and its function.
fn jtag_passages() -> Value {
    json!({"mode": "JTAG", "kind": "debug", "pin": "IO0", "state": "TCK", "printed": "TCK",
           "quote": ["JTAG DEBUG", "IO0 CARRIES TCK IN JTAG MODE"], "page": 4})
}

/// The ESP32-S31 desktop run joined passages with marks of its own
/// (" | ", " — ", "..."), and one such row refused its whole chunk, the
/// good rows with it. Now each row is judged on its own: the good row is
/// written at once, only the bad one goes back, with why (to give
/// separate passages), and the answer that gives it as a list of passages
/// is held. The marks are never parsed.
#[test]
fn a_bad_row_goes_back_alone_and_passages_hold_where_a_joined_quote_does_not() -> Fallible {
    let mut joined = jtag_passages();
    joined["quote"] = json!("JTAG DEBUG | IO0 CARRIES TCK IN JTAG MODE");
    let (ran, _) = modes_run(vec![
        modes("m1", json!([download_low(), joined])),
        // Only the row sent back, now as passages.
        modes("m2", json!([jtag_passages()])),
    ])?;
    assert_eq!(ran.devices_sent.len(), 2, "{}", ran.record);
    let again = &ran.devices_sent[1];
    assert!(
        again.contains(
            "IO0 in JTAG: the quote is not printed on page 4 as given. Give the quote as a list of passages"
        ),
        "{again}"
    );
    assert!(
        !again.contains("Download Boot:"),
        "the good row went back: {again}"
    );
    for id in ["pin/IO0/mode/download_boot", "pin/IO0/mode/jtag"] {
        let decision = ran
            .outcome
            .ledger
            .get(id)
            .ok_or_else(|| format!("no {id}\n{}", ran.record))?;
        assert_eq!(decision.status, Status::Settled, "{id}\n{}", ran.record);
    }
    let jtag = ran
        .outcome
        .ledger
        .get("pin/IO0/mode/jtag")
        .ok_or("no JTAG decision")?;
    assert_eq!(
        jtag.candidates[0].evidence[0].quote,
        "JTAG DEBUG \u{2026} IO0 CARRIES TCK IN JTAG MODE"
    );
    assert_eq!(
        stage(&ran, "modes")?,
        ("done".into(), "2 pin state(s) read.".into())
    );
    Ok(())
}

/// Attempts count per row: a row that never holds is left open, with why,
/// after its own three answers; its good neighbour, held at the first, is
/// written all the same.
#[test]
fn a_row_that_never_holds_is_left_open_alone_after_its_attempts() -> Fallible {
    let mut joined = jtag_passages();
    joined["quote"] = json!("JTAG DEBUG \u{2014} IO0 CARRIES TCK IN JTAG MODE");
    let (ran, _) = modes_run(vec![
        modes("m1", json!([download_low(), joined.clone()])),
        modes("m2", json!([joined.clone()])),
        modes("m3", json!([joined])),
    ])?;
    assert_eq!(ran.devices_sent.len(), 3, "{}", ran.record);
    let boot = ran
        .outcome
        .ledger
        .get("pin/IO0/mode/download_boot")
        .ok_or_else(|| format!("no boot decision\n{}", ran.record))?;
    assert_eq!(boot.status, Status::Settled, "{}", ran.record);
    let jtag = ran
        .outcome
        .ledger
        .get("pin/IO0/mode/jtag")
        .ok_or_else(|| format!("no JTAG decision\n{}", ran.record))?;
    assert_eq!(jtag.status, Status::Open, "{}", ran.record);
    assert!(jtag.answer.is_none());
    assert!(
        jtag.question
            .contains("Not written: IO0 in JTAG: the quote is not printed on page 4"),
        "{}",
        jtag.question
    );
    let (status, reason) = stage(&ran, "modes")?;
    assert_eq!(status, "open", "{reason}");
    assert!(
        reason.starts_with("1 pin state(s) read; not written: IO0 in JTAG"),
        "{reason}"
    );
    Ok(())
}

/// The ESP32-S31's Table 4-3 (page 20): under "Boot Mode GPIO61 GPIO60",
/// SPI Boot is "1 Any value" and Joint Download Boot "0 1". The desktop
/// run on v0.28 added "1", "0" and "Any value" to the pins as functions
/// and made a rule from the don't-care. Made up the same way: IO61 (GPIO61
/// and U0TXD) and IO60 (GPIO60 only). The states are typed: two levels
/// each for IO61, a level and a don't-care for IO60, the printed words
/// beside them. No function is added; the don't-care gives no rule; the
/// levels on IO61, which has no default, give rules that any of its
/// functions sets off.
#[test]
fn a_boot_table_gives_levels_and_a_dont_care_and_adds_no_function() -> Fallible {
    let table = "EXR-6 PIN TABLE PIN NAME TYPE FUNCTIONS 1 IN P - 2 GND P - 3 IO61 I/O GPIO61, U0TXD 4 NC - - 5 OUT O - 6 IO60 I/O GPIO60";
    let page = "TABLE 4-3. CHIP BOOT MODE CONTROL BOOT MODE GPIO61 GPIO60 \
        SPI BOOT MODE1 1 ANY VALUE JOINT DOWNLOAD BOOT MODE 2 0 1";
    let rows = pins_with("p1", |rows| {
        rows[2] = json!({"number": "3", "name": "IO61", "type": "I/O", "functions": [
            {"label": "GPIO61", "direction": "bidirectional"},
            {"label": "U0TXD", "direction": "output"},
        ]});
        rows[5] = json!({"number": "6", "name": "IO60", "type": "I/O", "functions": [
            {"label": "GPIO60", "direction": "bidirectional"},
        ]});
    });
    let row = |pin: &str, mode: &str, state: &str, printed: &str, line: &str| {
        json!({"mode": mode, "kind": "strapping", "pin": pin, "state": state,
            "printed": printed, "page": 4, "quote": [
                "TABLE 4-3. CHIP BOOT MODE CONTROL", "BOOT MODE GPIO61 GPIO60", line]})
    };
    let spi = "SPI BOOT MODE1 1 ANY VALUE";
    let joint = "JOINT DOWNLOAD BOOT MODE 2 0 1";
    let (ran, session) = modes_run_on(
        table,
        page,
        rows,
        vec![modes(
            "m1",
            json!([
                row("IO61", "SPI Boot", "high", "1", spi),
                row("IO61", "Joint Download Boot", "low", "0", joint),
                row("IO60", "SPI Boot", "dont-care", "Any value", spi),
                row("IO60", "Joint Download Boot", "high", "1", joint),
            ]),
        )],
    )?;
    assert_eq!(ran.devices_sent.len(), 1, "{}", ran.record);
    for (id, value) in [
        ("pin/IO61/mode/spi_boot", "high"),
        ("pin/IO61/mode/joint_download_boot", "low"),
        ("pin/IO60/mode/spi_boot", "dont-care"),
        ("pin/IO60/mode/joint_download_boot", "high"),
    ] {
        let decision = ran
            .outcome
            .ledger
            .get(id)
            .ok_or_else(|| format!("no {id}\n{}", ran.record))?;
        assert_eq!(decision.status, Status::Settled, "{id}\n{}", ran.record);
        assert_eq!(
            decision.answer.as_ref().map(|a| a.value.as_str()),
            Some(value),
            "{id}"
        );
    }
    // No "0", "1" or "Any value" function on either pin.
    assert_eq!(
        functions_of(&session, "IO61").0,
        ["GPIO61".to_string(), "U0TXD".into()]
    );
    assert_eq!(functions_of(&session, "IO60").0, ["GPIO60".to_string()]);
    assert_eq!(
        stage(&ran, "modes")?,
        ("done".into(), "4 pin state(s) read.".into())
    );
    // The don't-care gives no rule. IO60's non-dont-care strapping level is
    // retained even though IO60 only has one function (GPIO60). IO61's two
    // mutually exclusive boot modes consolidate into ONE mode-dependent
    // strapping rule citing both modes instead of two conflicting warnings.
    let citing = |mode: &str| {
        ran.outcome
            .ledger
            .decisions()
            .iter()
            .filter(|d| d.id.starts_with("rules/"))
            .filter(|d| {
                d.answer
                    .as_ref()
                    .is_some_and(|a| a.why.contains(mode))
            })
            .count()
    };
    assert_eq!(citing("pin/IO60/mode/spi_boot"), 0, "{}", ran.record);
    assert_eq!(
        citing("pin/IO60/mode/joint_download_boot"),
        1,
        "{}",
        ran.record
    );
    assert_eq!(citing("pin/IO61/mode/spi_boot"), 1, "{}", ran.record);
    assert_eq!(
        citing("pin/IO61/mode/joint_download_boot"),
        1,
        "{}",
        ran.record
    );
    let io61_rules = ran
        .outcome
        .ledger
        .decisions()
        .iter()
        .filter(|d| d.id.starts_with("rules/"))
        .filter(|d| {
            d.answer
                .as_ref()
                .is_some_and(|a| a.why.contains("pin/IO61/mode/"))
        })
        .count();
    assert_eq!(
        io61_rules, 1,
        "IO61's mutually exclusive boot modes must consolidate into 1 mode-dependent rule"
    );
    Ok(())
}
