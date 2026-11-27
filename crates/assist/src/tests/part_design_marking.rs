//! The part plugin's marking step (P5): the page by its heading or the
//! model, the lines held to that page, then onto the made part's model.
use super::*;
use sparksmith_core::library::Definition;
use sparksmith_core::library::marking::MarkingItem;

/// [`datasheet`] with a fourth page, the device marking.
fn marked_datasheet(dir: &tempfile::TempDir) -> Fallible<String> {
    let path = dir.path().join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &words(
                "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I",
                "PIN 1 IN PIN 2 GND PIN 3 EN ",
            ),
            &words(
                "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                "ORDERING INFORMATION EXR-6DBVR SOT-23-6 TAPE AND REEL",
                "ORDERABLE PART NUMBERS ",
            ),
            &words(
                "DEVICE MARKING LINE 1 EXR-6DBVR LINE 2 X6 YYWW WHERE YYWW IS THE DATE CODE",
                "THE MARKING IS LASER ETCHED ON THE TOP OF THE PACKAGE ",
            ),
        ]),
    )?;
    Ok(path.to_string_lossy().into_owned())
}

/// The marking as the model reads it: the part number, then a code and the
/// date placeholder; `code` is the second line's first part.
fn lines(id: &str, code: &str) -> Value {
    says(
        id,
        "marking",
        json!({"lines": [
            {"parts": [{"text": "EXR-6DBVR", "kind": "part_number"}]},
            {"parts": [{"text": code, "kind": "text"},
                       {"text": "YYWW", "kind": "placeholder", "name": "date"}]}]}),
    )
}

fn marking_run(person: Chooser, answers: Vec<Value>) -> Fallible<(Ran, Session)> {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let mut replies = vec![
        pages("a1", 2),
        package("a2", "SOT-23-6"),
        values("a3", 0.95),
        pin_rows("a4"),
    ];
    replies.extend(answers);
    let ran = run_as(
        &bundle()?,
        person,
        marked_datasheet(&dir)?,
        "Exemplar EXR-6DBVR",
        replies,
        &mut session,
    )?;
    Ok((ran, session))
}

/// The made component draft's marking template, if it has one.
fn drafted_template(session: &Session) -> Option<String> {
    let engine = session.engine();
    let component = engine.project().library.components.first()?.id;
    match &engine.drafts().get(component)?.definition {
        Definition::Component(c) => c.marking.as_ref().and_then(|m| {
            m.items.iter().find_map(|item| match item {
                MarkingItem::Text { template, .. } => Some(template.0.clone()),
                _ => None,
            })
        }),
        _ => None,
    }
}

const TEMPLATE: &str = "{mpn}\nX6 {var:date}";

#[test]
fn the_marking_page_found_by_its_heading_is_read_and_put_on_the_model() -> Fallible {
    let (ran, session) = marking_run(Chooser::default(), vec![lines("m1", "X6")])?;
    let (outcome, result) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{result}\n{}", ran.record);
    assert_eq!(result["marking"], "marked", "{result}\n{}", ran.record);
    // The heading named the page: one model request, for the lines, with
    // the marking page's text.
    assert_eq!(ran.marking_sent.len(), 1, "{:?}", ran.marking_sent);
    assert!(ran.marking_sent[0].contains("Give the marking of"));
    assert!(ran.marking_sent[0].contains("DEVICE MARKING"));
    let marking = ran
        .outcome
        .ledger
        .get("marking/text")
        .ok_or("no marking decision")?;
    assert_eq!(marking.status, Status::Settled, "{}", ran.record);
    let answer = marking.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(answer.value, TEMPLATE);
    assert!(
        answer
            .verified
            .iter()
            .any(|v| v.by == "on-cited-page" && v.ok)
    );
    // On the made part's component draft: the part number and the date
    // filled in per placed part.
    assert_eq!(drafted_template(&session).as_deref(), Some(TEMPLATE));
    match &ran.outcome.end {
        End::Ended(ended) => assert!(
            ended
                .summary
                .contains("Its marking reads EXR-6DBVR / X6 YYWW (page 4"),
            "{}",
            ended.summary
        ),
        other => return Err(format!("{other:?}").into()),
    }
    Ok(())
}

/// The slice's acceptance case: a marking not on its cited page is caught.
#[test]
fn a_marking_line_its_page_does_not_print_goes_back_with_the_reason() -> Fallible {
    let (ran, session) = marking_run(
        Chooser::default(),
        vec![lines("m1", "X7"), lines("m2", "X6")],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["marking"], "marked", "{result}\n{}", ran.record);
    assert_eq!(ran.marking_sent.len(), 2, "{:?}", ran.marking_sent);
    assert!(
        ran.marking_sent[1].contains("Not printed on page 4 as given")
            && ran.marking_sent[1].contains("X7"),
        "{}",
        ran.marking_sent[1]
    );
    assert_eq!(drafted_template(&session).as_deref(), Some(TEMPLATE));
    Ok(())
}

/// Lines the page never bears out go to the person, who leaves the part
/// unmarked: nothing is put on the model, and the decision stays
/// unverified.
#[test]
fn a_marking_never_borne_out_goes_to_the_person() -> Fallible {
    let person = Chooser {
        acts: vec!["leave"],
        ..Chooser::default()
    };
    let (ran, session) = marking_run(
        person,
        vec![lines("m1", "X7"), lines("m2", "X7"), lines("m3", "X7")],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["marking"], "unmarked", "{result}\n{}", ran.record);
    assert_eq!(ran.marking_sent.len(), 3, "the policy's three tries");
    let shown = ran
        .person
        .items
        .iter()
        .find(|(layout, _)| layout == "marking")
        .ok_or("the marking item was not shown")?;
    assert_eq!(shown.1["rows"][1]["state"], "check", "{}", shown.1);
    assert_eq!(shown.1["rows"][0]["state"], "ok", "{}", shown.1);
    assert_eq!(shown.1["source"]["page"], 4);
    let marking = ran
        .outcome
        .ledger
        .get("marking/text")
        .ok_or("no marking decision")?;
    assert_eq!(marking.status, Status::Unverified);
    assert_eq!(
        marking.answer.as_ref().map(|a| a.value.as_str()),
        Some("none")
    );
    assert_ne!(drafted_template(&session).as_deref(), Some(TEMPLATE));
    Ok(())
}

/// A datasheet that shows no marking: the model is asked for the page once
/// and the part stays unmarked.
#[test]
fn a_datasheet_without_a_marking_leaves_the_part_unmarked() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = run(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["marking"], "unmarked", "{result}\n{}", ran.record);
    assert_eq!(ran.marking_sent.len(), 1, "{:?}", ran.marking_sent);
    assert!(ran.marking_sent[0].contains("Find the page that shows the part's marking"));
    assert_eq!(
        ran.outcome
            .ledger
            .get("marking/text")
            .and_then(|d| d.answer.as_ref())
            .map(|a| a.value.as_str()),
        Some("none")
    );
    Ok(())
}

/// The person marks the part with lines the page does not bear out: the
/// decision is theirs, and the lines are put on the model as read.
#[test]
fn the_person_marks_the_part_with_the_lines_as_read() -> Fallible {
    let person = Chooser {
        acts: vec!["apply"],
        ..Chooser::default()
    };
    let (ran, session) = marking_run(
        person,
        vec![lines("m1", "X7"), lines("m2", "X7"), lines("m3", "X7")],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["marking"], "marked", "{result}\n{}", ran.record);
    let marking = ran
        .outcome
        .ledger
        .get("marking/text")
        .ok_or("no marking decision")?;
    assert_eq!(marking.status, Status::Settled);
    assert_eq!(
        marking.answer.as_ref().map(|a| a.by.as_str()),
        Some("person")
    );
    assert_eq!(
        drafted_template(&session).as_deref(),
        Some("{mpn}\nX7 {var:date}")
    );
    Ok(())
}

/// A line longer than a marking template takes is printed on the page,
/// but the engine refuses it: its words go back to the model.
#[test]
fn what_the_engine_refuses_goes_back_to_the_model_in_its_words() -> Fallible {
    let long = "THE MARKING IS LASER ETCHED ON THE TOP OF THE PACKAGE".repeat(3);
    let long = says(
        "m1",
        "marking",
        json!({"lines": [{"parts": [{"text": long, "kind": "text"}]}]}),
    );
    let (ran, session) = marking_run(Chooser::default(), vec![long, lines("m2", "X6")])?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["marking"], "marked", "{result}\n{}", ran.record);
    assert_eq!(ran.marking_sent.len(), 2, "{:?}", ran.marking_sent);
    assert!(
        ran.marking_sent[1].contains("The engine refused the marking"),
        "{}",
        ran.marking_sent[1]
    );
    assert_eq!(drafted_template(&session).as_deref(), Some(TEMPLATE));
    Ok(())
}
