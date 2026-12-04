//! The part plugin's pin-rule stage (P4) on a real session with a scripted
//! model: typed rows filled into the bundle's templates, each held to its
//! page and by the engine (preview, explain_rules cases, rule_sweep),
//! then applied to the made part. The strapping rule comes from the device
//! modes (P3b). The datasheet and its restrictions are made up for these
//! tests.
use super::*;
use sparksmith_core::library::Definition;

/// The pin table's page states the restrictions under the table.
const RULES_TABLE: &str = "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 IO3 I/O U0TXD 4 NC - 5 OUT O 6 IO6 I/O U0RXD \
     PIN NOTES IO3 IS A STRAPPING PIN: IO3 LOW AT RESET SELECTS DOWNLOAD BOOT. \
     U0TXD ON IO3 AND U0RXD ON IO6 CANNOT BE USED TOGETHER. \
     EMAC AND LCD SHARE PINS.";

/// The rows as read: IO3 and IO6 each a GPIO and a UART function.
fn io_pins(id: &str) -> Value {
    let two = |number: &str, name: &str, uart: &str| {
        json!({"number": number, "name": name, "type": "I/O", "functions": [
            {"label": name, "direction": "bidirectional"},
            {"label": uart, "direction": "bidirectional"},
        ]})
    };
    pins_with(id, |rows| {
        rows[2] = two("3", "IO3", "U0TXD");
        rows[5] = two("6", "IO6", "U0RXD");
    })
}

fn rules(id: &str, rows: Value) -> Value {
    says(id, "pin-rules", json!({ "rules": rows }))
}

/// The device modes as read: IO3 low at reset selects Download Boot, which
/// gives the strapping rule `strapping_IO3`.
fn strapped(id: &str) -> Value {
    says(
        id,
        "device-modes",
        json!({"modes": [{"mode": "Download Boot", "kind": "strapping", "pin": "IO3",
            "state": "low", "quote": "IO3 LOW AT RESET SELECTS DOWNLOAD BOOT", "page": 1}]}),
    )
}

fn exclusion(quote: &str, page: u32) -> Value {
    json!({"template": "exclusion", "pins": ["IO3", "IO6"], "functions": ["U0TXD", "U0RXD"],
           "message": "U0TXD and U0RXD cannot be used together.", "quote": quote, "page": page})
}

/// The exclusion the page states.
fn stated() -> Value {
    exclusion("U0TXD ON IO3 AND U0RXD ON IO6 CANNOT BE USED TOGETHER", 1)
}

fn rules_run(person: Chooser, answers: Vec<Value>) -> Fallible<(Ran, Session)> {
    let mut session = profiled_session();
    let mut replies = vec![io_pins("p1")];
    replies.extend(answers);
    let ran = pins_run_as(person, RULES_TABLE, replies, &mut session)?;
    Ok((ran, session))
}

/// The made component's rule labels: its draft's, or once published, its
/// latest revision's.
fn written_rules(session: &Session) -> Vec<String> {
    let engine = session.engine();
    let library = &engine.project().library;
    let Some(component) = library.components.first().map(|c| c.id) else {
        return Vec::new();
    };
    let drafted = engine.drafts().get(component).map(|d| d.definition.clone());
    let latest = || {
        library
            .latest_components()
            .into_iter()
            .find(|p| p.id == component)
            .map(|p| Definition::Component(p.definition.clone()))
    };
    match drafted.or_else(latest) {
        Some(Definition::Component(c)) => c.pin_rules.iter().map(|r| r.label.clone()).collect(),
        _ => Vec::new(),
    }
}

fn rules_sent(ran: &Ran) -> Vec<&String> {
    ran.rules_sent.iter().collect()
}

/// The 24 November mistake, rebuilt: a warning that fires on every design.
/// A USB rule naming functions that are not the pins' defaults warns with
/// nothing selected; explain_rules' negative case catches it, the words
/// go back, and the exclusion the page states is applied.
#[test]
fn a_warning_that_always_fires_goes_back_and_the_stated_rule_is_applied() -> Fallible {
    let always = json!({"template": "usb", "pins": ["IO3", "IO6"], "functions": ["U0TXD", "U0RXD"],
        "trigger": "IO3", "message": "IO3 and IO6 carry USB.",
        "quote": "U0TXD ON IO3 AND U0RXD ON IO6 CANNOT BE USED TOGETHER", "page": 1});
    let (ran, session) = rules_run(
        Chooser::default(),
        vec![rules("r1", json!([always])), rules("r2", json!([stated()]))],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    let sent = rules_sent(&ran);
    assert_eq!(sent.len(), 2, "{}", ran.record);
    assert!(
        sent[1].contains("usb_IO3_IO6 gives warn with nothing selected"),
        "{}",
        sent[1]
    );
    assert_eq!(written_rules(&session), ["exclusion_IO3_IO6"]);
    let rule = ran
        .outcome
        .ledger
        .get("rules/exclusion_IO3_IO6")
        .ok_or("no rule decision")?;
    assert_eq!(rule.status, Status::Settled, "{}", ran.record);
    Ok(())
}

/// The other half, rebuilt: a forbid across two pins its source does not
/// name (EMAC and LCD share pins, read as an exclusion of two other
/// pins' functions). The quote does not name them: refused before the
/// engine is asked; the exclusion the page states is applied.
#[test]
fn a_rule_across_pins_its_source_does_not_name_goes_back() -> Fallible {
    let (ran, session) = rules_run(
        Chooser::default(),
        vec![
            rules("r1", json!([exclusion("EMAC AND LCD SHARE PINS", 1)])),
            rules(
                "r2",
                json!([exclusion(
                    "U0TXD ON IO3 AND U0RXD ON IO6 CANNOT BE USED TOGETHER",
                    1
                )]),
            ),
        ],
    )?;
    let sent = rules_sent(&ran);
    assert_eq!(sent.len(), 2, "{}", ran.record);
    assert!(
        sent[1].contains("the quote does not name IO3, IO6, U0TXD, U0RXD"),
        "{}",
        sent[1]
    );
    assert_eq!(written_rules(&session), ["exclusion_IO3_IO6"]);
    Ok(())
}

/// A restriction no page states is written only when the person accepts
/// it; a stated one stands.
#[test]
fn a_rule_without_a_source_is_written_only_when_the_person_accepts_it() -> Fallible {
    let person = Chooser {
        acts: vec!["apply"],
        values: vec![json!({"cells": [
            {"row": "exclusion_IO3_IO6", "column": "choice", "value": "accept"}]})],
        ..Chooser::default()
    };
    let (ran, session) = rules_run(
        person,
        vec![strapped("m1"), rules("r1", json!([exclusion("", 0)]))],
    )?;
    let shown = ran
        .person
        .items
        .iter()
        .find(|(layout, _)| layout == "rules")
        .ok_or("the rules item was not shown")?;
    assert_eq!(
        shown.1["rows"][0]["source"], "person, no source",
        "{}",
        shown.1
    );
    assert_eq!(
        shown.1["rows"][0]["choice"], "",
        "unanswered until the person says"
    );
    let mut written = written_rules(&session);
    written.sort();
    assert_eq!(
        written,
        ["exclusion_IO3_IO6", "strapping_IO3"],
        "{}",
        ran.record
    );
    Ok(())
}

/// Left unanswered, a rule without a source is not written.
#[test]
fn an_unanswered_rule_without_a_source_is_not_written() -> Fallible {
    let person = Chooser {
        acts: vec!["apply"],
        ..Chooser::default()
    };
    let (_, session) = rules_run(
        person,
        vec![strapped("m1"), rules("r1", json!([exclusion("", 0)]))],
    )?;
    assert_eq!(written_rules(&session), ["strapping_IO3"]);
    Ok(())
}

/// The guard on the source check: a datasheet prints names its own way
/// (here in lower case, with punctuation); each pin and function is
/// matched as a printed word, so the right rule is accepted.
#[test]
fn a_right_exclusion_whose_quote_prints_its_names_is_accepted() -> Fallible {
    let table = RULES_TABLE.replace(
        "U0TXD ON IO3 AND U0RXD ON IO6 CANNOT BE USED TOGETHER.",
        "Note: u0txd (on io3) and u0rxd (on io6) cannot be used together.",
    );
    let mut session = profiled_session();
    let ran = pins_run_as(
        Chooser::default(),
        &table,
        vec![
            io_pins("p1"),
            rules(
                "r1",
                json!([exclusion(
                    "u0txd (on io3) and u0rxd (on io6) cannot be used together",
                    1
                )]),
            ),
        ],
        &mut session,
    )?;
    assert_eq!(rules_sent(&ran).len(), 1, "{}", ran.record);
    assert_eq!(written_rules(&session), ["exclusion_IO3_IO6"]);
    let rule = ran
        .outcome
        .ledger
        .get("rules/exclusion_IO3_IO6")
        .ok_or("no rule decision")?;
    assert_eq!(rule.status, Status::Settled, "{}", ran.record);
    Ok(())
}

/// Pins the person left unapplied: the rules stage is not reached, its
/// decision stays open with why, and no model request is made for it.
#[test]
fn rules_wait_for_applied_pins() -> Fallible {
    let odd = pins_with("p1", |rows| rows[5] = row("6", "FB", "S", Some("input")));
    let person = Chooser {
        acts: vec!["leave"],
        ..Chooser::default()
    };
    let ran = pins_run_as(
        person,
        S_TABLE,
        vec![odd, fb_vote("v1", "input"), fb_vote("v2", "output")],
        &mut profiled_session(),
    )?;
    assert!(rules_sent(&ran).is_empty());
    let open = ran.outcome.ledger.get("rules").ok_or("no rules decision")?;
    assert_eq!(open.status, Status::Open);
    assert!(open.answer.is_none());
    assert!(
        open.question
            .contains("Not reached: the pins were not applied."),
        "{}",
        open.question
    );
    Ok(())
}

/// The ledger after the rules item: a sourced rule the person left as it
/// was stays the model's; one whose message the person edited is the
/// person's, measured as changed; one the person accepted without a
/// source is the person's.
#[test]
fn only_the_rules_the_person_changed_are_the_persons() -> Fallible {
    use crate::engine::measure::{Measure, measure, read_record};
    let reserved = json!({"template": "reserved", "pins": ["IO6"], "functions": ["IO6"],
        "trigger": "U0RXD", "message": "IO6 is kept as IO6.", "quote": "", "page": 0});
    let person = Chooser {
        acts: vec!["apply"],
        values: vec![json!({"cells": [
            {"row": "exclusion_IO3_IO6", "column": "message",
             "value": "U0TXD and U0RXD exclude each other."},
            {"row": "reserved_IO6", "column": "choice", "value": "accept"}]})],
        ..Chooser::default()
    };
    let (ran, session) = rules_run(
        person,
        vec![
            strapped("m1"),
            rules(
                "r1",
                json!([
                    exclusion("U0TXD ON IO3 AND U0RXD ON IO6 CANNOT BE USED TOGETHER", 1),
                    reserved
                ]),
            ),
        ],
    )?;
    let mut written = written_rules(&session);
    written.sort();
    assert_eq!(
        written,
        ["exclusion_IO3_IO6", "reserved_IO6", "strapping_IO3"],
        "{}",
        ran.record
    );
    let measured: Measure = serde_json::from_str(&ran.measure)?;
    assert_eq!(measured, measure(&read_record(&ran.record)?));
    let rule = |id: &str| {
        measured
            .decisions
            .iter()
            .find(|d| d.id == id)
            .cloned()
            .ok_or(format!("{id} not measured"))
    };
    let kept = rule("rules/strapping_IO3")?;
    assert_eq!(kept.by, "model", "{kept:?}");
    assert!(!kept.person && !kept.changed && !kept.confirmed, "{kept:?}");
    let edited = rule("rules/exclusion_IO3_IO6")?;
    assert_eq!(edited.by, "person", "{edited:?}");
    assert!(edited.person && edited.changed, "{edited:?}");
    let accepted = rule("rules/reserved_IO6")?;
    assert_eq!(accepted.by, "person", "{accepted:?}");
    assert!(accepted.person, "{accepted:?}");
    Ok(())
}

/// The EXR-6 whose notes state a boot mode for each of IO3 and IO6.
const TWO_MODES_TABLE: &str = "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 IO3 I/O U0TXD 4 NC - 5 OUT O 6 IO6 I/O U0RXD \
     PIN NOTES IO3 LOW AT RESET SELECTS DOWNLOAD BOOT. IO6 HIGH AT RESET SELECTS SPI BOOT. \
     U0TXD ON IO3 AND U0RXD ON IO6 CANNOT BE USED TOGETHER.";

/// An answer larger than the run can read at once: `count` copies of
/// `row` under `field`, each with a long message or quote.
fn too_large(id: &str, step: &str, field: &str, row: Value, count: usize) -> Value {
    let mut answer = serde_json::Map::new();
    answer.insert(field.into(), Value::Array(vec![row; count]));
    says(id, step, Value::Object(answer))
}

/// No fixed cap on the rules or the device modes: what one answer cannot
/// carry is read in chunks of pin-table rows, sized like the pin table's.
/// The first answer for rows 1 to 6 is too large, so rows 1 to 3 are asked,
/// then 4 to 6 (sized on what 1 to 3 took). The device modes of each chunk
/// give that chunk's strapping rule, each from its own decision and page,
/// and the model's exclusion is read in the rules' first chunk.
#[test]
fn modes_and_rules_past_one_answer_are_read_in_chunks_of_rows() -> Fallible {
    let long = "A".repeat(400);
    let mode = |pin: &str, mode: &str, state: &str, quote: &str| {
        json!({"mode": mode, "kind": "strapping", "pin": pin, "state": state,
               "quote": quote, "page": 1})
    };
    let mut session = profiled_session();
    let ran = pins_run_as(
        Chooser::default(),
        TWO_MODES_TABLE,
        vec![
            io_pins("p1"),
            too_large(
                "m0",
                "device-modes",
                "modes",
                mode("IO3", "Download Boot", "low", &long),
                80,
            ),
            says(
                "m1",
                "device-modes",
                json!({"modes": [mode("IO3", "Download Boot", "low",
                    "IO3 LOW AT RESET SELECTS DOWNLOAD BOOT")]}),
            ),
            says(
                "m2",
                "device-modes",
                json!({"modes": [mode("IO6", "SPI Boot", "high",
                    "IO6 HIGH AT RESET SELECTS SPI BOOT")]}),
            ),
            too_large(
                "r0",
                "pin-rules",
                "rules",
                json!({"template": "exclusion", "pins": ["IO3", "IO6"],
                    "functions": ["U0TXD", "U0RXD"], "message": long, "quote": "", "page": 0}),
                80,
            ),
            rules("r1", json!([stated()])),
            rules("r2", json!([])),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["pins"], "applied", "{result}\n{}", ran.record);
    for (sent, what) in [(&ran.devices_sent, "modes"), (&ran.rules_sent, "rules")] {
        assert_eq!(sent.len(), 3, "{what}\n{}", ran.record);
        assert!(sent[0].contains("rows 1 to 6"), "{what}: {}", sent[0]);
        assert!(sent[1].contains("rows 1 to 3"), "{what}: {}", sent[1]);
        assert!(sent[2].contains("rows 4 to 6"), "{what}: {}", sent[2]);
    }
    let mut written = written_rules(&session);
    written.sort();
    assert_eq!(
        written,
        ["exclusion_IO3_IO6", "strapping_IO3", "strapping_IO6"],
        "{}",
        ran.record
    );
    for (rule, mode) in [
        ("rules/strapping_IO3", "pin/IO3/mode/download_boot"),
        ("rules/strapping_IO6", "pin/IO6/mode/spi_boot"),
    ] {
        let decision = ran.outcome.ledger.get(rule).ok_or(rule)?;
        assert_eq!(decision.status, Status::Settled, "{rule}\n{}", ran.record);
        let why = &decision.answer.as_ref().ok_or(rule)?.why;
        assert!(why.starts_with(&format!("From {mode}, page 1:")), "{why}");
        let held = ran.outcome.ledger.get(mode).ok_or(mode)?;
        assert_eq!(held.status, Status::Settled, "{mode}");
    }
    Ok(())
}

/// A session where an earlier run made the part, wrote its pin rule and
/// ended unpublished (no maker in its name), its drafts kept: what a second
/// run on the same part meets.
fn drafts_left(dir: &tempfile::TempDir) -> Fallible<(Session, String)> {
    let mut session = profiled_session();
    let sheet = datasheet_with(dir, "SOT-23-6", RULES_TABLE)?;
    let mut first = vec![
        pages("a1", 2),
        package("a2", "SOT-23-6"),
        values("a3", 0.95),
        io_pins("p1"),
    ];
    first.push(rules("r1", json!([stated()])));
    let one = run_as(
        &bundle()?,
        Chooser::default(),
        sheet.clone(),
        "EXR-6DBVR",
        first,
        &mut session,
    )?;
    let (outcome, _) = result(&one.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{}", one.record);
    assert_eq!(written_rules(&session), ["exclusion_IO3_IO6"]);
    assert!(!session.engine().drafts().items.is_empty());
    Ok((session, sheet))
}

/// The second run, as `person` answers.
fn again(session: &mut Session, sheet: String, person: Chooser) -> Fallible<Ran> {
    let replies = vec![
        pages("b1", 2),
        package("b2", "SOT-23-6"),
        values("b3", 0.95),
        io_pins("q1"),
        rules("s1", json!([])),
    ];
    run_as(
        &bundle()?,
        person,
        sheet,
        "Exemplar EXR-6DBVR",
        replies,
        session,
    )
}

/// Drafts another run left (or the person's edits) are never gone on with
/// silently: the person is asked first. Discarding them drops them and
/// drafts the part from its published revision in one step, and the run
/// goes on from there; stopping changes nothing.
#[test]
fn drafts_a_part_has_already_are_the_person_s_to_discard_or_keep() -> Fallible {
    let dir = tempfile::tempdir()?;

    // Discard: asked, dropped and drafted again as one edit, published.
    let (mut session, sheet) = drafts_left(&dir)?;
    let ran = again(&mut session, sheet, Chooser::default())?;
    assert_eq!(
        ran.person.shown.first().map(String::as_str),
        Some("part/drafts"),
        "{}",
        ran.record
    );
    let card = ran
        .outcome
        .ledger
        .get("part/drafts")
        .ok_or("no drafts card")?;
    let offered: Vec<&str> = card.candidates.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(offered, ["discard", "continue", "stop"]);
    assert!(card.candidates[0].title.contains("start from revision 1"));
    assert_eq!(
        card.answer.as_ref().map(|a| a.value.as_str()),
        Some("discard")
    );
    // One apply_all holds the discards and the new closure: one undo step.
    let batches: Vec<&str> = ran
        .record
        .lines()
        .filter(|l| l.contains("project.apply_all") && l.contains("library.discard_draft"))
        .collect();
    assert_eq!(batches.len(), 1, "{}", ran.record);
    assert!(batches[0].contains("library.draft_closure"));
    let (outcome, _) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{}", ran.record);
    assert!(
        written_rules(&session).is_empty(),
        "the earlier rule is gone"
    );

    // Stop: nothing changes; the drafts and their rule stay, unpublished.
    let (mut session, sheet) = drafts_left(&dir)?;
    let before = session.engine().drafts().items.clone();
    let ran = again(
        &mut session,
        sheet,
        Chooser {
            picks: vec![("part/drafts", "stop")],
            ..Chooser::default()
        },
    )?;
    let (outcome, _) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Cancelled, "{}", ran.record);
    assert_eq!(session.engine().drafts().items, before);
    assert_eq!(written_rules(&session), ["exclusion_IO3_IO6"]);
    Ok(())
}
