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

/// The made component's marking template, if it has one: its draft's, or
/// once the part is published, its latest revision's.
fn drafted_template(session: &Session) -> Option<String> {
    let engine = session.engine();
    let library = &engine.project().library;
    let component = library.components.first()?.id;
    let drafted = engine.drafts().get(component).map(|d| d.definition.clone());
    let latest = || {
        library
            .latest_components()
            .into_iter()
            .find(|p| p.id == component)
            .map(|p| Definition::Component(p.definition.clone()))
    };
    match drafted.or_else(latest)? {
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
    // Marked, the part goes on to be published.
    assert_eq!(outcome, Outcome::Made, "{result}\n{}", ran.record);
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
    // Then published: the run's sentence says so, the marking and the
    // publishing each in their stage's line; the marking as read stays in
    // the ledger.
    match &ran.outcome.end {
        End::Ended(ended) => assert_eq!(ended.summary, "Made and published Exemplar EXR-6DBVR."),
        other => return Err(format!("{other:?}").into()),
    }
    let line = |stage: &str| {
        result["stages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["stage"] == stage)
            .map(|s| (s["status"].clone(), s["reason"].clone()))
    };
    assert_eq!(
        line("marking").map(|(status, _)| status),
        Some(json!("done")),
        "{result}"
    );
    assert!(
        line("publish").is_some_and(|(_, reason)| reason
            .as_str()
            .is_some_and(|r| r.starts_with("Published as EXR-6DBVR"))),
        "{result}"
    );
    let read = ran
        .outcome
        .ledger
        .get("marking/text")
        .and_then(|d| d.answer.as_ref())
        .map(|a| a.value.clone())
        .unwrap_or_default();
    assert!(read.contains("X6"), "{read}");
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

/// The person's own mark: a square, drawn for this test.
const ARTWORK: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10"/></svg>"#;

/// A run with the person's artwork (`artwork`, a file written into the
/// run's folder) and its licence as further inputs.
fn artwork_run(
    artwork: &[u8],
    name: &str,
    licence: &str,
) -> Fallible<(PluginOutcome, Vec<String>, Session)> {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let config = local_config(131_072)?;
    let mut backend = openai(
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            pin_rows("a4"),
        ],
        &config,
    );
    let file = dir.path().join(name);
    std::fs::write(&file, artwork)?;
    let mut inputs = serde_json::Map::new();
    inputs.insert("datasheets".into(), json!([datasheet(&dir, "SOT-23-6")?]));
    inputs.insert("part".into(), json!("Exemplar EXR-6DBVR"));
    inputs.insert("artwork".into(), json!([file.to_string_lossy()]));
    inputs.insert("artwork_licence".into(), json!(licence));
    let bundle = bundle()?;
    let outcome = run_plugin(
        PluginRun {
            bundle: &bundle,
            inputs,
            grant: config.reach.grant(),
            config: &config,
            named: None,
            via: String::new(),
            window: false,
            keep: None,
            cache: None,
            log: None,
            children: &[],
        },
        &mut backend,
        &mut session,
        &mut Chooser::default(),
        &AtomicBool::new(false),
    )?;
    let sent = backend
        .wire
        .posts
        .iter()
        .map(|(_, _, body, _)| body["messages"].to_string())
        .collect();
    Ok((outcome, sent, session))
}

/// The person's SVG, held by the run, is the marking: put on the top face
/// with its licence, and the datasheet is not read for a marking.
#[test]
fn the_person_s_artwork_is_the_marking() -> Fallible {
    let (outcome, sent, session) = artwork_run(ARTWORK.as_bytes(), "mark.svg", "CC0-1.0")?;
    let (_, result) = result(&outcome)?;
    assert_eq!(result["marking"], "marked", "{result}");
    assert!(
        !sent.iter().any(|s| {
            s.contains("Find the page that shows the part's marking")
                || s.contains("Give the marking of")
        }),
        "no model request for the marking"
    );
    let decided = outcome
        .ledger
        .get("marking/text")
        .and_then(|d| d.answer.as_ref())
        .ok_or("no marking decision")?;
    assert_eq!(decided.value, "artwork:mark.svg");
    assert_eq!(decided.by, "person");
    let engine = session.engine();
    let component = engine
        .project()
        .library
        .components
        .first()
        .ok_or("no part")?
        .id;
    let Some(Definition::Component(c)) = engine.drafts().get(component).map(|d| &d.definition)
    else {
        return Err("no component draft".into());
    };
    let spec = c.marking.as_ref().ok_or("no marking")?;
    let licence = spec.items.iter().find_map(|item| match item {
        MarkingItem::Artwork {
            licence, size_nm, ..
        } => Some((licence.clone(), *size_nm)),
        _ => None,
    });
    let (licence, size) = licence.ok_or("no artwork item")?;
    assert_eq!(licence.as_deref(), Some("CC0-1.0"));
    assert!(size.iter().all(|nm| nm.get() > 0), "sized to the top face");
    Ok(())
}

/// Artwork without its licence is refused before anything is asked; a
/// file that is not an SVG whatever its name is refused by the host.
#[test]
fn artwork_without_a_licence_or_not_an_svg_is_refused() -> Fallible {
    let (outcome, sent, _) = artwork_run(ARTWORK.as_bytes(), "mark.svg", " ")?;
    match &outcome.end {
        End::Failed(why) => assert!(why.contains("give the licence of mark.svg"), "{why}"),
        other => return Err(format!("{other:?}").into()),
    }
    assert!(sent.is_empty(), "nothing was asked");
    let (outcome, _, _) = artwork_run(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR", "mark.svg", "CC0-1.0")?;
    match &outcome.end {
        End::Failed(why) => assert!(
            why.contains("mark.svg is image/png; this input takes image/svg+xml"),
            "{why}"
        ),
        other => return Err(format!("{other:?}").into()),
    }
    Ok(())
}

/// A run on [`datasheet`] whose fourth page is `fourth`, with no outline
/// heading that names the marking: the model finds the page.
fn fourth_page_run(fourth: &str, answers: Vec<Value>) -> Fallible<(Ran, Session)> {
    let dir = tempfile::tempdir()?;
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
            &words(fourth, "EACH FIELD AS PRINTED ON THE PART "),
        ]),
    )?;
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
        Chooser::default(),
        path.to_string_lossy().into_owned(),
        "Exemplar EXR-6DBVR",
        replies,
        &mut session,
    )?;
    Ok((ran, session))
}

/// The live demo's mistake, made up: the model takes a nomenclature page
/// for the marking page, which prints the part number but nothing that
/// names a marking. Its evidence, the words it quotes as naming the
/// marking, is not printed there: the page goes back with that reason
/// before any line is read. Given none, the part stays unmarked.
#[test]
fn a_page_whose_quote_is_not_printed_there_is_not_the_marking_page() -> Fallible {
    let (ran, _) = fourth_page_run(
        "DEVICE NOMENCLATURE EXR-6DBVR EXR-6 THE DEVICE DBV THE PACKAGE R TAPE AND REEL",
        vec![
            says(
                "m1",
                "marking-page",
                json!({"document": "exr6.pdf", "page": 4, "quote": "DEVICE MARKING"}),
            ),
            says(
                "m2",
                "marking-page",
                json!({"document": "exr6.pdf", "page": 0}),
            ),
        ],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["marking"], "unmarked", "{result}\n{}", ran.record);
    assert_eq!(ran.marking_sent.len(), 2, "{:?}", ran.marking_sent);
    assert!(
        ran.marking_sent[1]
            .contains("the words \\\"DEVICE MARKING\\\" are not printed on page 4 of exr6.pdf"),
        "{}",
        ran.marking_sent[1]
    );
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

/// A marking page that never says "marking": headed "top-side mark". The
/// model cites it with those words, which are printed there, so the page
/// stands on its evidence and is recorded with it; its lines are read and
/// put on the model.
#[test]
fn a_page_headed_top_side_mark_is_the_marking_page_by_its_quote() -> Fallible {
    let (ran, session) = fourth_page_run(
        "TOP-SIDE MARK LINE 1 EX6 LINE 2 YYWW WHERE YYWW IS THE DATE CODE",
        vec![
            says(
                "m1",
                "marking-page",
                json!({"document": "exr6.pdf", "page": 4, "quote": "TOP-SIDE MARK"}),
            ),
            says(
                "m2",
                "marking",
                json!({"lines": [
                    {"parts": [{"text": "EX6", "kind": "text"}]},
                    {"parts": [{"text": "YYWW", "kind": "placeholder", "name": "date"}]}]}),
            ),
        ],
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["marking"], "marked", "{result}\n{}", ran.record);
    let page = ran
        .outcome
        .ledger
        .get("marking/page")
        .ok_or("no marking page decision")?;
    assert_eq!(page.status, Status::Settled, "{}", ran.record);
    let answer = page.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(
        (answer.value.as_str(), answer.by.as_str()),
        ("page 4 of exr6.pdf", "model")
    );
    assert_eq!(page.candidates[0].evidence[0].quote, "TOP-SIDE MARK");
    assert_eq!(
        drafted_template(&session).as_deref(),
        Some("EX6\n{var:date}")
    );
    Ok(())
}

/// A page the model keeps citing with words it does not print goes to the
/// person once the policy's tries are spent; they say no page shows the
/// marking, and the part stays unmarked as theirs.
#[test]
fn a_page_never_borne_out_goes_to_the_person() -> Fallible {
    let cite = |id: &str| {
        says(
            id,
            "marking-page",
            json!({"document": "exr6.pdf", "page": 4, "quote": "DEVICE MARKING"}),
        )
    };
    let dir = tempfile::tempdir()?;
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
                "DEVICE NOMENCLATURE EXR-6DBVR EXR-6 THE DEVICE DBV THE PACKAGE R",
                "EACH FIELD AS PRINTED ON THE PART ",
            ),
        ]),
    )?;
    let mut session = profiled_session();
    let ran = run_as(
        &bundle()?,
        Chooser {
            picks: vec![("marking/page", "none")],
            ..Chooser::default()
        },
        path.to_string_lossy().into_owned(),
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            pin_rows("a4"),
            cite("m1"),
            cite("m2"),
            cite("m3"),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["marking"], "unmarked", "{result}\n{}", ran.record);
    assert_eq!(ran.marking_sent.len(), 3, "the policy's three tries");
    assert!(
        ran.person.shown.iter().any(|id| id == "marking/page"),
        "{:?}",
        ran.person.shown
    );
    let marking = ran
        .outcome
        .ledger
        .get("marking/text")
        .and_then(|d| d.answer.as_ref())
        .map(|a| (a.value.clone(), a.by.clone()));
    assert_eq!(marking, Some(("none".into(), "person".into())));
    assert_eq!(
        drafted_template(&session),
        None,
        "confirming no marking page must clear generator default {{mpn}}"
    );
    Ok(())
}

/// RC2 D5 regression: answering `page: 0` ("no marking page") must clear the
/// generator's default `{mpn}` laser text so the draft stays truly unmarked.
#[test]
fn rc2_d5_no_marking_page_zero_clears_default_mpn() -> Fallible {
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
    assert_eq!(
        drafted_template(&session),
        None,
        "page: 0 (no marking page) must clear default {{mpn}} from component draft"
    );
    Ok(())
}

/// RC2 Must-Fix #1 regression: submitting an invented marking (`ZZ9Q`)
/// repeatedly on a text-bearing marking diagram page (2412 LM393NG p. 6 style)
/// MUST be refused on every attempt, NEVER fall back to `page_image`, and NEVER
/// store `ZZ9Q` in the component draft.
#[test]
fn rc2_repeated_wrong_marking_zz9q_is_never_stored_via_page_image() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("lm393.pdf");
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
            "MARKING DIAGRAMS\nA = Assembly Location\nWL = Wafer Lot\nYY = Year\nWW = Work Week\nEXR-6DBVR\nAWL\nYYWW\n",
        ]),
    )?;
    let mut session = profiled_session();
    let bad = |id: &str| {
        says(
            id,
            "marking",
            json!({"lines": [{"parts": [{"text": "ZZ9Q", "kind": "text"}]}]}),
        )
    };
    let ran = run_as(
        &bundle()?,
        Chooser {
            acts: vec!["leave"],
            ..Chooser::default()
        },
        path.to_string_lossy().into_owned(),
        "Exemplar EXR-6DBVR",
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            pin_rows("a4"),
            bad("m1"),
            bad("m2"),
            bad("m3"),
        ],
        &mut session,
    )?;
    let (_, result) = result(&ran.outcome)?;
    assert_eq!(result["marking"], "unmarked", "{result}\n{}", ran.record);
    assert_eq!(
        ran.marking_sent.len(),
        3,
        "all 3 attempts must stay on text verification without page_image acceptance"
    );
    assert!(
        !ran.record.contains("read_from_page_image"),
        "wrong marking ZZ9Q on text page must NEVER switch to page_image:\n{}",
        ran.record
    );
    assert_ne!(drafted_template(&session).as_deref(), Some("ZZ9Q"));
    assert_eq!(
        drafted_template(&session),
        None,
        "left-unmarked draft must have no marking template (no ZZ9Q and no default {{mpn}})"
    );
    Ok(())
}
