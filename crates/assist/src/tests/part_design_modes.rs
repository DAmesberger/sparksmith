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
    assert_eq!(
        stage(&ran, "defaults")?,
        (
            "not_reached".into(),
            "Not reached: the pins were not read.".into()
        )
    );
    assert_eq!(stage(&ran, "pins")?.0, "failed");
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
    assert_eq!(
        stage(&ran, "defaults")?,
        (
            "done".into(),
            "2 set; 1 with none, a state at reset.".into()
        )
    );
    // The summary is one sentence; each stage's outcome is in the result,
    // the chain in its order (pins, defaults, device modes, rules, marking,
    // publishing).
    let stages: Vec<&str> = result["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["stage"].as_str())
        .collect();
    assert_eq!(
        stages,
        [
            "package", "pins", "defaults", "modes", "rules", "marking", "publish"
        ],
        "{result}"
    );
    assert_eq!(
        summary(&ran),
        "Made and published Exemplar EXR-6DBVR; marking open.",
        "{result}"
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

/// Both pins read as SPI0's clock, every attempt the same: the reading
/// that breaks the part's own rules.
fn sck_run(person: Chooser) -> Fallible<Ran> {
    let sck = |id: &str| defaults(id, &[("3", "SCK", "SCK"), ("6", "SCK", "SCK")]);
    pins_run_as(
        person,
        SCK_TABLE,
        vec![
            two_function_rows("p1"),
            sck("d1"),
            sck("d2"),
            sck("d3"),
            sck("d4"),
        ],
        &mut profiled_session(),
    )
}

/// The defaults item the run showed: its data.
fn defaults_item(ran: &Ran) -> Fallible<&Value> {
    ran.person
        .items
        .iter()
        .find(|(layout, _)| layout == "defaults")
        .map(|(_, data)| data)
        .ok_or_else(|| format!("no defaults item\n{}", ran.record).into())
}

/// The P3 case: defaults that break the part's own rules. Both pins start
/// as SPI0's clock, a single signal; the preview of the document with the
/// defaults finds the conflict, the model is told, and nothing is applied
/// until the defaults hold. With every attempt spent the same way, no
/// default is written; the person is asked (the policy says so), and when
/// they leave them, the decisions stay open with why.
#[test]
fn a_default_that_breaks_a_rule_is_caught_by_the_preview() -> Fallible {
    let ran = sck_run(Chooser {
        acts: vec!["leave"],
        ..Chooser::default()
    })?;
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
                .contains("Not written: the person left them open."),
            "{}",
            decision.question
        );
    }
    assert_eq!(stage(&ran, "defaults")?.0, "open");
    assert!(
        summary(&ran).ends_with("; 2 questions open (defaults, marking)."),
        "{}",
        summary(&ran)
    );
    // The item said why they were open.
    let item = defaults_item(&ran)?;
    assert!(
        item["summary"]
            .as_str()
            .is_some_and(|s| s.contains("With these defaults the part breaks its own rules")),
        "{item}"
    );
    Ok(())
}

/// A pin left open reaches the person: the defaults item offers each
/// pin's own functions, marks the one read with the page that prints it,
/// and shows the pin table's page beside them. The person's choices go
/// through the same engine checks and are written as theirs: the read
/// value stays as the candidate, the answer is the person's.
#[test]
fn the_person_sets_the_defaults_the_model_could_not() -> Fallible {
    let ran = sck_run(Chooser {
        acts: vec!["apply"],
        values: vec![json!({"chosen": {"default/0": ["EN"], "default/1": ["SCK"]}})],
        ..Chooser::default()
    })?;
    let item = defaults_item(&ran)?;
    let pin3 = &item["pins"][0];
    assert_eq!(pin3["heading"], "Pin 3: the table prints SCK", "{item}");
    let titles: Vec<&str> = pin3["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["title"].as_str())
        .collect();
    assert_eq!(
        titles,
        ["EN", "SCK (read)", "None: a state at reset"],
        "{item}"
    );
    assert_eq!(pin3["options"][1]["evidence"][0]["quote"], "SCK");
    assert_eq!(item["source"]["page"], 1, "{item}");
    for (pin, value, read) in [("3", "EN", "SCK"), ("6", "SCK", "SCK")] {
        let id = format!("pin/{pin}/default");
        let ((got, by), status) =
            answered(&ran, &id).map_err(|e| format!("{e}\n{}", ran.record))?;
        assert_eq!(
            (got.as_str(), by.as_str(), status),
            (value, "person", Status::Settled),
            "pin {pin}\n{}",
            ran.record
        );
        let decision = ran.outcome.ledger.get(&id).ok_or("no decision")?;
        assert_eq!(
            decision.candidates.first().map(|c| c.value.as_str()),
            Some(read),
            "pin {pin}: the read value stays beside the person's"
        );
    }
    assert_eq!(stage(&ran, "defaults")?.0, "done");
    assert!(
        stage(&ran, "defaults")?.1.starts_with("2 set"),
        "{:?}",
        stage(&ran, "defaults")?
    );
    Ok(())
}

/// The person's choice is held like the model's: a choice that still
/// breaks the part's rules is not written and not sent to the model. The
/// same item shows again with the engine's words beside the pins it
/// refused, and the person's next, valid choice is written as theirs.
#[test]
fn a_persons_refused_default_shows_the_item_again_and_the_next_is_written() -> Fallible {
    let ran = sck_run(Chooser {
        acts: vec!["apply", "apply"],
        values: vec![
            json!({"chosen": {"default/0": ["SCK"], "default/1": ["SCK"]}}),
            json!({"chosen": {"default/0": ["EN"]}}),
        ],
        ..Chooser::default()
    })?;
    let shown: Vec<&Value> = ran
        .person
        .items
        .iter()
        .filter(|(layout, _)| layout == "defaults")
        .map(|(_, data)| data)
        .collect();
    assert_eq!(shown.len(), 2, "shown, then again\n{}", ran.record);
    let again = shown[1];
    assert!(
        again["summary"]
            .as_str()
            .is_some_and(|s| s.starts_with("The engine refuses these choices:")),
        "{again}"
    );
    for pin in 0..2 {
        assert!(
            again["pins"][pin]["check"]
                .as_str()
                .is_some_and(|s| s.contains("breaks its own rules")),
            "pin {pin}: the engine's words beside it\n{again}"
        );
    }
    assert_eq!(shown[0]["pins"][0]["check"], "", "nothing refused at first");
    // The second choice: EN on pin 3, SCK still on pin 6.
    for (pin, value) in [("3", "EN"), ("6", "SCK")] {
        let id = format!("pin/{pin}/default");
        let ((got, by), status) =
            answered(&ran, &id).map_err(|e| format!("{e}\n{}", ran.record))?;
        assert_eq!(
            (got.as_str(), by.as_str(), status),
            (value, "person", Status::Settled),
            "pin {pin}"
        );
    }
    Ok(())
}

/// The ESP32-S31 run: a pin table over pages 14 and 15, and pin 45's note
/// on page 15 ("IO36 is pulled up internally within the module"), which
/// the model reads as no default. Before, that was refused until the model
/// named a function (GPIO36 in the final demo), and the item cited page 14.
/// Made up: the EXR-6 table on page 1, its notes on page 2. "No default"
/// is a typed answer: it goes to the person at once, with "None: a state
/// at reset (read)" cited on page 2.
#[test]
fn a_default_the_person_is_asked_for_is_cited_on_the_page_that_prints_it() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &words(DEFAULT_TABLE, "PIN 1 IN PIN 2 GND PIN 3 EN "),
            &words(
                "PIN TABLE CONTINUED NOTES EN IS PULLED UP INTERNALLY WITHIN THE MODULE",
                "PIN NOTES ",
            ),
            &words(
                "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                "ORDERING INFORMATION EXR-6DBVR SOT-23-6 TAPE AND REEL",
                "ORDERABLE PART NUMBERS ",
            ),
        ]),
    )?;
    let note = |id: &str| {
        defaults(
            id,
            &[("3", "IS PULLED UP INTERNALLY WITHIN THE MODULE", "")],
        )
    };
    let mut replies = vec![
        says(
            "a1",
            "find-pages",
            json!({"document": "exr6.pdf", "pin_table": 1, "pin_table_last": 2,
                   "drawing": 3, "ordering": 4}),
        ),
        package("a2", "SOT-23-6"),
        values("a3", 0.95),
        two_function_rows("p1"),
    ];
    replies.push(note("d1"));
    let ran = run_as(
        &bundle()?,
        Chooser::default(),
        path.to_string_lossy().into_owned(),
        "Exemplar EXR-6DBVR",
        replies,
        &mut profiled_session(),
    )?;
    let item = defaults_item(&ran)?;
    let pin3 = &item["pins"][0];
    let none = pin3["options"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|o| o["title"] == "None: a state at reset (read)")
        .ok_or_else(|| format!("no read none\n{item}"))?;
    let cited = &none["evidence"][0];
    assert_eq!(
        (cited["page"].as_u64(), cited["location"].as_str()),
        (Some(2), Some("pin table")),
        "{item}"
    );
    assert_eq!(item["source"]["page"], 2, "{item}");
    // "No default" is a typed answer: the model is asked once, never
    // pressed to name a function; the person confirms it.
    assert_eq!(asked(&ran).len(), 1, "{}", ran.record);
    assert!(
        item["summary"]
            .as_str()
            .is_some_and(|s| s.contains("The model reads no default for pin 3")),
        "{item}"
    );
    Ok(())
}

/// The bench's answers, run as the bench runs a case: on the case whose
/// defaults break the part's rules, the defaults item opens and names no
/// decision. Answered with the truth, the bench has nothing to answer it
/// with and the run waits there, as the headless ESP32 run did. Answered
/// as the cards recommend themselves, the item gets its primary action
/// with nothing changed; with nothing chosen it has nothing to apply and
/// comes back unchanged, so after a few presses the bench records a stall
/// and the run waits, instead of pressing until the step limit (the
/// benchmark's ESP32 runs: about 9,900 presses). Every card that came up
/// is recorded with what was chosen and why.
#[test]
fn the_bench_answering_as_recommended_goes_past_an_item_and_records_the_cards() -> Fallible {
    use crate::engine::bench::{Answers, Corpus, run_corpus};
    let work = tempfile::tempdir()?;
    let case = work.path().join("cases").join("exr6-sck");
    std::fs::create_dir_all(&case)?;
    let sheet = datasheet_with(&work, "SOT-23-6", SCK_TABLE)?;
    std::fs::copy(&sheet, case.join("exr6.pdf"))?;
    std::fs::write(
        case.join("case.json"),
        json!({"id": "exr6-sck", "split": "dev",
            "inputs": {"datasheets": ["exr6.pdf"], "part": "Exemplar EXR-6DBVR"},
            "truth": [{"decision": "package/generator", "value": "tabbed", "source": "the drawing"}]})
        .to_string(),
    )?;
    let replies = || {
        let sck = |id: &str| defaults(id, &[("3", "SCK", "SCK"), ("6", "SCK", "SCK")]);
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            two_function_rows("p1"),
            sck("d1"),
            sck("d2"),
            sck("d3"),
            sck("d4"),
            says("dm", "device-modes", json!({"modes": []})),
            says("ar", "pin-rules", json!({"rules": []})),
            says("am", "marking-page", json!({"page": 0})),
        ]
    };
    let bundle = bundle()?;
    let mut config = local_config(131_072)?;
    config.reach = crate::chat::ChatLibrary::locate()?.plugin_reach;
    let folders = vec![case];
    let score = |answers: Answers, out: &str| -> Fallible<crate::engine::bench::CaseScore> {
        let mut backend = openai(replies(), &config);
        let scores = run_corpus(
            &Corpus {
                bundle: &bundle,
                config: &config,
                named: None,
                grant: config.reach.grant(),
                cases: &folders,
                out: Some(&work.path().join(out)),
                log: None,
                answers,
            },
            &mut backend,
            &mut || Ok(profiled_session()),
            None,
            &AtomicBool::new(false),
        )?;
        scores.into_iter().next().ok_or_else(|| "no score".into())
    };
    let defaults_card = |s: &crate::engine::bench::CaseScore| {
        s.cards
            .iter()
            .find(|c| c.card == "item" && c.what == "defaults")
            .cloned()
    };

    let truth = score(Answers::Truth, "truth")?;
    assert_eq!(truth.ended, "waiting", "{truth:?}");
    let card = defaults_card(&truth).ok_or("no defaults card")?;
    assert_eq!((card.chosen.as_str(), card.by.as_str()), ("", "none"));

    let recommended = score(Answers::Recommended, "recommended")?;
    assert_eq!(recommended.ended, "partial", "{recommended:?}");
    let card = defaults_card(&recommended).ok_or("no defaults card")?;
    assert_eq!(
        (card.chosen.as_str(), card.by.as_str()),
        ("apply", "primary")
    );
    // An empty apply on the defaults item tries the (read) recommendations
    // once; when the engine refuses them and a second empty apply changes
    // nothing, the item closes and leaves the pins open instead of stalling.
    let defaults: Vec<&str> = recommended
        .cards
        .iter()
        .filter(|c| c.card == "item" && c.what == "defaults")
        .map(|c| c.by.as_str())
        .collect();
    assert_eq!(defaults, ["primary", "primary"], "{defaults:?}");
    assert!(
        recommended.cards.iter().any(|c| c.by == "recommended"),
        "later decisions are answered as recommended: {:?}",
        recommended.cards
    );
    // No decision answered with the case's truth, none left unanswered, none stalled.
    assert!(
        recommended
            .cards
            .iter()
            .all(|c| c.by != "none" && c.by != "truth" && c.by != "stall"),
        "{:?}",
        recommended.cards
    );
    // The cards are kept with the case's score.
    let kept = std::fs::read_to_string(
        work.path()
            .join("recommended")
            .join("exr6-sck")
            .join(crate::engine::bench::SCORE_FILE),
    )?;
    assert!(
        kept.contains("\"by\": \"primary\"") && kept.contains("\"by\": \"recommended\""),
        "{kept}"
    );
    // And the project the run left, drafts included, for a check of the
    // part itself.
    let project = sparksmith_io::persistence::read_project(
        &work
            .path()
            .join("recommended")
            .join("exr6-sck")
            .join(crate::engine::bench::PROJECT_FILE),
    )?;
    assert!(
        serde_json::to_string(&project)?.contains("EXR-6DBVR"),
        "the made part is in the kept project"
    );
    Ok(())
}
