//! Step 3 of the part plugin (P6): checks, review and publishing, once,
//! with the part number the datasheet prints, so the next run finds it.
use super::*;
use std::path::Path;

/// The made part's run up to its publishing card, on `sheet`.
fn made(sheet: String, part: &str, person: Chooser, session: &mut Session) -> Fallible<Ran> {
    run_as(
        &bundle()?,
        person,
        sheet,
        part,
        vec![
            pages("a1", 2),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
        ],
        session,
    )
}

/// A decision's answer: its value, who gave it, and whether a verifier
/// held it to its page.
fn answered(ran: &Ran, id: &str) -> Option<(String, String, bool)> {
    let answer = ran.outcome.ledger.get(id)?.answer.as_ref()?;
    Some((
        answer.value.clone(),
        answer.by.clone(),
        answer
            .verified
            .iter()
            .any(|v| v.by == "printed-on-page" && v.ok),
    ))
}

/// The part numbers `query` finds in the libraries.
fn found(session: &mut Session, query: &str) -> Vec<String> {
    let reply = session.dispatch(json!({"command": "library.search", "params": {"query": query}}));
    reply["result"]["result"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hit| hit["entry"]["mpn"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn the_part_is_published_once_and_a_second_run_on_its_number_ends_at_step_0() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let sheet = datasheet(&dir, "SOT-23-6")?;
    let ran = made(
        sheet.clone(),
        "Exemplar EXR-6DBVR",
        Chooser::default(),
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    let End::Ended(ended) = &ran.outcome.end else {
        return Err("the run did not end".into());
    };
    // The run's sentence, and the publishing in its stage's line.
    assert_eq!(
        ended.summary,
        "Made and published Exemplar EXR-6DBVR; marking open."
    );
    let publish = card["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["stage"] == "publish")
        .ok_or("no publish stage")?;
    assert_eq!(publish["status"], "done", "{card}");
    assert!(
        publish["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("Published as EXR-6DBVR by Exemplar")),
        "{card}"
    );
    // The person has no library folder: the card says so, and nothing more
    // is asked.
    assert!(
        publish["reason"]
            .as_str()
            .is_some_and(|r| r.contains("no library folder that takes writes")),
        "{card}"
    );
    // The part number is the one the ordering table prints (single verified
    // document candidate -> auto-settled without pausing on a 1-option card);
    // the maker is not printed on the pages read, so it still asks the person
    // and stays unverified.
    assert_eq!(
        answered(&ran, "part/number"),
        Some(("EXR-6DBVR".into(), "rule:printed-on-page".into(), true))
    );
    assert_eq!(
        answered(&ran, "part/manufacturer"),
        Some(("Exemplar".into(), "person".into(), false))
    );
    assert_eq!(
        answered(&ran, "part/publish").map(|(value, by, _)| (value, by)),
        Some(("publish".into(), "person".into()))
    );
    // The card said what publishing makes: each lineage with the revision
    // it gets, the made component's second and the Part's first, and that
    // the set is publishable.
    let card = ran
        .outcome
        .ledger
        .get("part/publish")
        .ok_or("no publish decision")?;
    let makes = card
        .candidates
        .iter()
        .find(|c| c.value == "publish")
        .and_then(|c| c.evidence.iter().find(|e| e.reference == "component.check"))
        .map(|e| e.quote.clone())
        .ok_or("the card shows no publish set")?;
    let (count, set) = makes
        .strip_prefix("publishable: ")
        .and_then(|rest| rest.split_once(" new revisions: "))
        .ok_or_else(|| format!("not a publish set: {makes}"))?;
    let lineages: Vec<&str> = set.split("; ").collect();
    assert_eq!(
        count.parse::<usize>()?,
        lineages.len(),
        "{makes}\n{}",
        ran.record
    );
    assert!(
        lineages
            .iter()
            .any(|l| l.starts_with("component ") && l.ends_with(" at revision 2")),
        "{makes}"
    );
    assert!(
        lineages
            .last()
            .is_some_and(|l| l.starts_with("part ") && l.ends_with(" at revision 1")),
        "{makes}"
    );
    let cards: Vec<&str> = ran.person.shown.iter().map(String::as_str).collect();
    // `part/number` auto-settled (single verified datasheet candidate);
    // `part/manufacturer` has only unverified `Source::Person` evidence so it
    // still asks, followed by the final `part/publish` gate.
    assert_eq!(
        cards,
        ["part/manufacturer", "part/publish"],
        "{}",
        ran.record
    );
    // Published in its own undo step, with no draft left open.
    let engine = session.engine();
    assert!(engine.drafts().items.is_empty(), "{}", ran.record);
    assert_eq!(
        engine.undo_step().and_then(|step| step.label),
        Some("Publish EXR-6DBVR".into())
    );
    assert_eq!(found(&mut session, "EXR-6DBVR"), ["EXR-6DBVR"]);
    // The next run on the same part number asks the model nothing and
    // makes nothing.
    let components = session.engine().project().library.components.len();
    let again = run_as(
        &bundle()?,
        Chooser::default(),
        sheet,
        "Exemplar EXR-6DBVR",
        Vec::new(),
        &mut session,
    )?;
    let (outcome, card) = result(&again.outcome)?;
    assert_eq!(
        (outcome, card["path"].as_str()),
        (Outcome::Made, Some("reused")),
        "{}",
        again.record
    );
    assert!(again.sent.is_empty() && again.pins_sent.is_empty());
    assert_eq!(
        session.engine().project().library.components.len(),
        components
    );
    Ok(())
}

#[test]
fn every_value_of_the_review_is_one_decision_of_the_ledger_with_its_page() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = made(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        Chooser::default(),
        &mut session,
    )?;
    let ledger = ran.outcome.ledger.value();
    let reply = session.dispatch(json!({"command": "assist.review_report", "params": {
        "ledger": ledger, "part": "EXR-6DBVR"}}));
    let values = reply["result"]["report"]["values"]
        .as_array()
        .ok_or_else(|| format!("no report: {reply}"))?;
    // The decisions read off a page: each is a value, and nothing else is.
    let mut paged: Vec<String> = ledger["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| {
            d["candidates"].as_array().into_iter().flatten().any(|c| {
                c["evidence"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|e| e["source"] == "document" && e["page"].as_u64() > Some(0))
            })
        })
        .filter_map(|d| d["id"].as_str().map(str::to_owned))
        .collect();
    let mut listed: Vec<String> = values
        .iter()
        .filter_map(|v| v["note"].as_str())
        .filter_map(|note| note.strip_prefix("decision "))
        .filter_map(|rest| rest.split(';').next())
        .map(str::to_owned)
        .collect();
    assert_eq!(listed.len(), values.len(), "each value names its decision");
    paged.sort();
    listed.sort();
    assert_eq!(listed, paged);
    for id in ["part/number", "package/code", "pin/1"] {
        assert!(listed.iter().any(|l| l == id), "{id} is in the review");
    }
    Ok(())
}

#[test]
fn a_part_number_with_a_space_is_taken_as_printed_not_split_off_the_name() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    // The name's last word alone (7731A) would be a wrong part number, and
    // the rest (Northwind Micro NWX) a wrong maker.
    let sheet = datasheet_ordering(
        &dir,
        "SOT-23-6",
        "NORTHWIND MICRO EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I",
        "NWX 7731A",
    )?;
    let ran = made(
        sheet.clone(),
        "Northwind Micro NWX 7731A",
        Chooser::default(),
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    // Both part number and manufacturer have a single verified datasheet
    // candidate, so both auto-settle without pausing on 1-option cards.
    assert_eq!(
        answered(&ran, "part/number"),
        Some(("NWX 7731A".into(), "rule:printed-on-page".into(), true))
    );
    assert_eq!(
        answered(&ran, "part/manufacturer"),
        Some((
            "Northwind Micro".into(),
            "rule:printed-on-page".into(),
            true
        ))
    );
    assert_eq!(
        ran.person.shown,
        ["part/publish"],
        "only the final publish gate pauses when both names are printed"
    );
    assert_eq!(found(&mut session, "NWX 7731A"), ["NWX 7731A"]);
    let again = run_as(
        &bundle()?,
        Chooser::default(),
        sheet,
        "Northwind Micro NWX 7731A",
        Vec::new(),
        &mut session,
    )?;
    let (outcome, card) = result(&again.outcome)?;
    assert_eq!(
        (outcome, card["path"].as_str()),
        (Outcome::Made, Some("reused")),
        "{}",
        again.record
    );
    Ok(())
}

#[test]
fn a_person_who_keeps_the_drafts_publishes_nothing() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let person = Chooser {
        picks: vec![("part/publish", "keep")],
        ..Chooser::default()
    };
    let ran = made(
        datasheet(&dir, "SOT-23-6")?,
        "Exemplar EXR-6DBVR",
        person,
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{card}\n{}", ran.record);
    let first = ran
        .outcome
        .ledger
        .get("part/publish")
        .and_then(|d| d.candidates.first())
        .ok_or("missing publish recommendation")?;
    assert_eq!(first.value, "keep");
    assert!(
        first
            .evidence
            .iter()
            .any(|e| e.reference == "pinout.unreviewed")
    );
    assert!(card["review_findings"].as_array().is_some_and(|rows| {
        rows.iter()
            .any(|r| r["code"] == "pinout.unreviewed" && r["count"] == 1)
    }));
    assert!(found(&mut session, "EXR-6DBVR").is_empty());
    assert!(!session.engine().drafts().items.is_empty());
    Ok(())
}

/// The shape of a vendor's datasheet whose ordering table runs over two
/// pages: the part's name is "<manufacturer> <part number>"; the title
/// page prints the manufacturer; the ordering table's first page (3) lists
/// other orderable numbers and its next page (4) the part's own. The part
/// number is found on page 4 and the manufacturer on page 1, each as its
/// page prints it; the name as typed is never taken whole.
#[test]
fn a_part_number_on_the_ordering_table_s_next_page_is_found_there() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exr6.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            &words(
                "NORTHWIND MICRO EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I",
                "PIN 1 IN PIN 2 GND PIN 3 EN ",
            ),
            &words(
                "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                "PACKAGING INFORMATION NWX7709A SOT-23-6 NWX7710A SOT-23-6 NWX7712A SOT-23-6",
                "ORDERABLE PART NUMBERS ",
            ),
            &words(
                "PACKAGING INFORMATION NWX7728A SOT-23-6 NWX7733A SOT-23-6 NWX7750A SOT-23-6",
                "ORDERABLE PART NUMBERS ",
            ),
        ]),
    )?;
    let mut session = profiled_session();
    let ran = made(
        path.to_string_lossy().into_owned(),
        "Northwind Micro NWX7733A",
        Chooser::default(),
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    assert_eq!(
        answered(&ran, "part/number"),
        Some(("NWX7733A".into(), "rule:printed-on-page".into(), true))
    );
    let number = ran.outcome.ledger.get("part/number").ok_or("no number")?;
    assert_eq!(number.candidates[0].evidence[0].page, 4);
    assert_eq!(
        answered(&ran, "part/manufacturer"),
        Some((
            "Northwind Micro".into(),
            "rule:printed-on-page".into(),
            true
        ))
    );
    Ok(())
}

/// The ordering table's header line.
const HEADER: &str = "ORDERABLE DEVICE PACKAGE PINS PACKING QTY";

/// A table row of the orderable number `number`.
fn row(number: &str) -> String {
    format!("{number} SOT-23-6 6 TAPE AND REEL 3000")
}

/// A datasheet of a pin table and a package drawing, then the pages
/// `after`, each its lines.
fn long_ordering(dir: &Path, after: &[Vec<String>]) -> Fallible<String> {
    let path = dir.join("nwx.pdf");
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    let mut pages = vec![
        words(
            "NORTHWIND MICRO EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I",
            "PIN 1 IN PIN 2 GND PIN 3 EN ",
        ),
        words(
            "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
            "ALL DIMENSIONS IN MILLIMETRES ",
        ),
    ];
    pages.extend(after.iter().map(|lines| lines.join("\n")));
    let pages: Vec<&str> = pages.iter().map(String::as_str).collect();
    std::fs::write(&path, crate::fixtures::text_pdf(&pages))?;
    Ok(path.to_string_lossy().into_owned())
}

/// A page of the ordering table: its title on the first, the header, and
/// a row of each of `numbers`.
fn table_page(title: &str, numbers: &[&str]) -> Vec<String> {
    let mut lines = vec![title.to_owned(), HEADER.to_owned()];
    lines.extend(numbers.iter().map(|n| row(n)));
    lines
}

/// The ordering table is followed to its end by its structure, however
/// many pages it runs over: here six, each repeating the header, the
/// part's row on the last (page 8). No count of pages stops the search;
/// the table does.
#[test]
fn a_part_number_on_the_ordering_table_s_sixth_page_is_found_there() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut after = vec![table_page(
        "PACKAGING INFORMATION",
        &["NWX7701A", "NWX7702A"],
    )];
    for numbers in [
        ["NWX7703A", "NWX7704A"],
        ["NWX7705A", "NWX7706A"],
        ["NWX7707A", "NWX7708A"],
        ["NWX7709A", "NWX7710A"],
        ["NWX7728A", "NWX7733A"],
    ] {
        after.push(table_page("PACKAGING INFORMATION (CONTINUED)", &numbers));
    }
    after.push(vec![
        "REVISION HISTORY".into(),
        "REV A FIRST RELEASE".into(),
    ]);
    let sheet = long_ordering(dir.path(), &after)?;
    let mut session = profiled_session();
    let ran = made(
        sheet,
        "Northwind Micro NWX7733A",
        Chooser::default(),
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    let number = ran.outcome.ledger.get("part/number").ok_or("no number")?;
    assert_eq!(number.candidates[0].evidence[0].page, 8);
    Ok(())
}

/// Past the ordering table's end the number is searched in the whole
/// document, and a hit ranks by where it stands. A later application note
/// that names the number in prose never wins: with nothing else, no
/// number is taken. A package-option addendum that prints it in a row of
/// the table's columns is taken, and over the note.
#[test]
fn a_mention_in_prose_never_wins_over_a_row_and_is_never_taken_alone() -> Fallible {
    let note = vec![
        "APPLICATION NOTE".to_owned(),
        "THE NWX7733A IN A BUCK CONVERTER".to_owned(),
    ];
    let history = vec![
        "REVISION HISTORY".to_owned(),
        "REV A FIRST RELEASE".to_owned(),
    ];
    let table = table_page("PACKAGING INFORMATION", &["NWX7709A", "NWX7710A"]);
    for (addendum, page) in [(false, None), (true, Some(6))] {
        let dir = tempfile::tempdir()?;
        let mut after = vec![table.clone(), history.clone(), note.clone()];
        if addendum {
            after.push(table_page("PACKAGE OPTION ADDENDUM", &["NWX7733A"]));
        }
        let sheet = long_ordering(dir.path(), &after)?;
        let mut session = profiled_session();
        let ran = made(
            sheet,
            "Northwind Micro NWX7733A",
            Chooser::default(),
            &mut session,
        )?;
        let found = ran
            .outcome
            .ledger
            .get("part/number")
            .and_then(|d| d.candidates.first())
            .map(|c| c.evidence[0].page);
        assert_eq!(found, page, "addendum {addendum}: {}", ran.record);
        if page.is_none() {
            let (_, card) = result(&ran.outcome)?;
            let publish = card["stages"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|s| s["stage"] == "publish")
                .ok_or("no publish stage")?;
            assert_eq!(publish["status"], "open", "{card}");
        }
    }
    Ok(())
}
/// A session whose person has one library folder, `My parts`, that takes
/// writes, in `dir`: the folder.
fn with_a_folder(dir: &Path) -> Fallible<(Session, PathBuf)> {
    let mut engine = sparksmith_core::Engine::profiled()?;
    engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
    let dirs = sparksmith_io::settings::UserDirs {
        config: dir.join("config"),
        cache: dir.join("cache"),
    };
    let mut session = Session::with_sources(
        engine,
        sparksmith_automation::session::sources::Sources::with_dirs(dirs)?,
    );
    let folder = dir.join("my-parts");
    let created = session.dispatch(json!({"command": "library.source.create", "params": {
        "path": folder.display().to_string(), "name": "My parts"}}));
    assert_eq!(created["ok"], true, "{created}");
    Ok((session, folder))
}

/// Published once, never made again: the published part goes to the
/// person's library folder too, on their word on the folder card, after
/// the folder's impact preview, with the preview and what the write did
/// in the ledger. A run in a
/// new project, whose own library is empty, finds it there and makes
/// nothing.
#[test]
fn a_published_part_goes_to_the_person_s_folder_and_a_new_project_reuses_it() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, folder) = with_a_folder(&dir.path().join("person"))?;
    let sheet = datasheet(&dir, "SOT-23-6")?;
    let ran = made(
        sheet.clone(),
        "Exemplar EXR-6DBVR",
        // The person allows the write when the app asks, after the card.
        Chooser {
            allows: vec!["library.publish_to_folder"],
            ..Chooser::default()
        },
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    let cards: Vec<&str> = ran.person.shown.iter().map(String::as_str).collect();
    // `part/number` auto-settled (single verified datasheet candidate).
    assert_eq!(
        cards,
        ["part/manufacturer", "part/publish", "part/folder"],
        "{}",
        ran.record
    );
    let publish = card["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["stage"] == "publish")
        .ok_or("no publish stage")?;
    assert!(
        publish["reason"]
            .as_str()
            .is_some_and(|r| r.contains("in your library folder My parts")),
        "{card}"
    );
    // The person picked the folder; the preview of that folder and what
    // the write did are in the ledger with their answer.
    let decided = ran
        .outcome
        .ledger
        .get("part/folder")
        .ok_or("no folder decision")?;
    let preview = decided
        .candidates
        .iter()
        .find(|c| c.value == "folder:0")
        .and_then(|c| {
            c.evidence
                .iter()
                .find(|e| e.reference == "library.promote_preview")
        })
        .map(|e| e.quote.clone())
        .ok_or("the card shows no preview")?;
    assert!(preview.contains("new to the folder"), "{preview}");
    let answer = decided.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(
        (answer.value.as_str(), answer.by.as_str()),
        ("folder:0", "person")
    );
    let written = answer
        .verified
        .iter()
        .find(|v| v.by == "folder-written")
        .ok_or("no write in the ledger")?;
    assert!(
        written.ok && written.note.contains("records written"),
        "{written:?}"
    );
    // The folder holds the part's lineages.
    assert!(
        std::fs::read_dir(folder.join("lineages"))?.count() > 0,
        "nothing was written to the folder"
    );

    // A new project: its own library is empty, the folder still has it.
    let revision = session.engine().revision();
    let started = session.dispatch(json!({"command": "project.new", "params": {
        "expected_revision": revision}}));
    assert_eq!(started["ok"], true, "{started}");
    assert!(session.engine().project().library.components.is_empty());
    let again = run_as(
        &bundle()?,
        Chooser::default(),
        sheet,
        "Exemplar EXR-6DBVR",
        Vec::new(),
        &mut session,
    )?;
    let (outcome, card) = result(&again.outcome)?;
    assert_eq!(
        (outcome, card["path"].as_str()),
        (Outcome::Made, Some("reused")),
        "{}",
        again.record
    );
    assert!(again.sent.is_empty() && again.pins_sent.is_empty());
    Ok(())
}

/// A session on fresh settings: no library folder at all, and the
/// person's own library to be created at `<dir>/data/My library`.
fn fresh(dir: &Path) -> Fallible<(Session, PathBuf)> {
    let mut engine = sparksmith_core::Engine::profiled()?;
    engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
    let dirs = sparksmith_io::settings::UserDirs {
        config: dir.join("config"),
        cache: dir.join("cache"),
    };
    let personal = dir.join("data").join("My library");
    let session = Session::with_sources(
        engine,
        sparksmith_automation::session::sources::Sources::with_dirs(dirs)?
            .with_personal(Some(personal.clone())),
    );
    Ok((session, personal))
}

/// A fresh install has no library folder. The first part published
/// creates the person's own library, on their yes on the card (and the
/// app's Allow once for the folder and the write): it is made where the
/// host says, listed as a source that takes writes, and the part is
/// published into it. A second run, in a new project, finds it there.
#[test]
fn the_first_publish_on_a_fresh_install_creates_the_person_s_library() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, personal) = fresh(&dir.path().join("person"))?;
    let sheet = datasheet(&dir, "SOT-23-6")?;
    let ran = made(
        sheet.clone(),
        "Exemplar EXR-6DBVR",
        Chooser {
            allows: vec!["library.source.personal", "library.publish_to_folder"],
            ..Chooser::default()
        },
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    let publish = card["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["stage"] == "publish")
        .ok_or("no publish stage")?;
    assert!(
        publish["reason"]
            .as_str()
            .is_some_and(|r| r.contains("My library, which this run created at")),
        "{card}"
    );
    // The card named the place on its choice to create the library, and
    // the person's yes is in the ledger with what the write did.
    let decided = ran
        .outcome
        .ledger
        .get("part/folder")
        .ok_or("no folder decision")?;
    let create = decided
        .candidates
        .iter()
        .find(|c| c.value == "create")
        .ok_or("no choice to create the library")?;
    assert!(
        create.title.contains(&personal.display().to_string()),
        "{}",
        create.title
    );
    let answer = decided.answer.as_ref().ok_or("unanswered")?;
    assert_eq!(answer.value, "create");
    assert!(
        answer
            .verified
            .iter()
            .any(|v| v.by == "folder-written" && v.ok)
    );
    // A source that takes writes, holding the part.
    let sources = session.dispatch(json!({"command": "library.sources", "params": {}}));
    let listed = sources["result"]["sources"]
        .as_array()
        .ok_or("sources")?
        .clone();
    assert_eq!(listed.len(), 1, "{sources}");
    assert_eq!(listed[0]["writable"], true);
    assert_eq!(listed[0]["name"], "My library");
    assert!(std::fs::read_dir(personal.join("lineages"))?.count() > 0);

    // A new project: the second run finds the part at step 0.
    let revision = session.engine().revision();
    let started = session.dispatch(json!({"command": "project.new", "params": {
        "expected_revision": revision}}));
    assert_eq!(started["ok"], true, "{started}");
    let again = run_as(
        &bundle()?,
        Chooser::default(),
        sheet,
        "Exemplar EXR-6DBVR",
        Vec::new(),
        &mut session,
    )?;
    let (outcome, card) = result(&again.outcome)?;
    assert_eq!(
        (outcome, card["path"].as_str()),
        (Outcome::Made, Some("reused")),
        "{}",
        again.record
    );
    assert!(again.sent.is_empty() && again.pins_sent.is_empty());
    Ok(())
}

/// [`made`] whose model answers the maker requests with `makers`, in
/// order, whatever other steps ask between them.
fn made_more(
    sheet: String,
    part: &str,
    person: Chooser,
    makers: Vec<Value>,
    session: &mut Session,
) -> Fallible<Ran> {
    let mut makers = std::collections::VecDeque::from(makers);
    let respond: crate::model::wire::Responder = Box::new(move |body: &Value| {
        if !body.to_string().contains("Find the company that makes") {
            return None;
        }
        makers.pop_front()
    });
    made(
        sheet,
        part,
        Chooser {
            respond: Some(respond),
            ..person
        },
        session,
    )
}

/// The model's maker: its name, page and quote.
fn maker(id: &str, name: &str, page: u32, quote: &str) -> Value {
    says(
        id,
        "maker",
        json!({"maker": name, "page": page, "quote": quote}),
    )
}

/// A datasheet whose cover page prints its maker in its footer.
fn signed(dir: &tempfile::TempDir) -> Fallible<String> {
    datasheet_with(
        dir,
        "SOT-23-6",
        "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I \
         COPYRIGHT 2026 EXEMPLAR DEVICES. ARM IS A TRADEMARK OF ARM LIMITED.",
    )
}

/// The model's requests for the maker.
fn maker_sent(ran: &Ran) -> Vec<&String> {
    ran.sent
        .iter()
        .filter(|text| text.contains("Find the company that makes"))
        .collect()
}

/// A part named by its number alone (as in the second M2 demo,
/// "TLV75733PDBVR"): the model reads the maker off the cover page, citing
/// the page and the words printed there; the words are on that page, so
/// the maker is the candidate the person confirms, and the part publishes.
#[test]
fn a_maker_the_model_cites_on_its_page_is_taken() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = made_more(
        signed(&dir)?,
        "EXR-6DBVR",
        Chooser::default(),
        vec![maker(
            "m1",
            "Exemplar Devices",
            1,
            "COPYRIGHT 2026 EXEMPLAR DEVICES",
        )],
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    assert_eq!(maker_sent(&ran).len(), 1, "{}", ran.record);
    let decided = ran
        .outcome
        .ledger
        .get("part/manufacturer")
        .ok_or("no manufacturer decision")?;
    let first = decided.candidates.first().ok_or("no candidate")?;
    assert_eq!(first.value, "Exemplar Devices", "{decided:?}");
    assert_eq!(first.evidence[0].page, 1);
    assert_eq!(first.evidence[0].quote, "COPYRIGHT 2026 EXEMPLAR DEVICES");
    // The model's cited maker is borne out by page 1, so it auto-settles
    // instead of pausing the person on a 1-option "Who makes EXR-6DBVR?" card.
    assert_eq!(
        answered(&ran, "part/manufacturer"),
        Some(("Exemplar Devices".into(), "model".into(), true))
    );
    assert_eq!(
        ran.person.shown,
        ["part/publish"],
        "verified single-candidate maker auto-advances straight to publish"
    );
    assert_eq!(found(&mut session, "EXR-6DBVR"), ["EXR-6DBVR"]);
    Ok(())
}

/// A quote the cited page does not print is refused, in words the model
/// reads; asked again, it quotes the page, and that maker is taken.
#[test]
fn a_maker_quote_not_on_its_page_is_refused_and_asked_again() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let ran = made_more(
        signed(&dir)?,
        "EXR-6DBVR",
        Chooser::default(),
        vec![
            maker("m1", "Exemplar Devices", 1, "EXEMPLAR DEVICES INCORPORATED"),
            maker(
                "m2",
                "Exemplar Devices",
                1,
                "COPYRIGHT 2026 EXEMPLAR DEVICES",
            ),
        ],
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    let sent = maker_sent(&ran);
    assert_eq!(sent.len(), 2, "{}", ran.record);
    assert!(
        sent[1].contains("page 1 does not print \\\"EXEMPLAR DEVICES INCORPORATED\\\""),
        "{}",
        sent[1]
    );
    assert_eq!(
        answered(&ran, "part/manufacturer").map(|(value, ..)| value),
        Some("Exemplar Devices".into())
    );
    Ok(())
}

/// The model finds no maker on the pages: the person is asked on the
/// maker card, and the part is published with the manufacturer they name.
/// Keeping the drafts there ends the run unpublished, as chosen.
#[test]
fn no_maker_on_the_pages_asks_the_person() -> Fallible {
    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let person = Chooser {
        acts: vec!["apply"],
        values: vec![json!({"fields": {"manufacturer": "Exemplar"}})],
        ..Chooser::default()
    };
    let ran = made_more(
        datasheet(&dir, "SOT-23-6")?,
        "EXR-6DBVR",
        person,
        vec![maker("m1", "", 0, "")],
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    let (_, shown) = ran
        .person
        .items
        .iter()
        .find(|(layout, _)| layout == "maker")
        .ok_or("the maker card was not shown")?;
    assert_eq!(shown["title"], "Who makes EXR-6DBVR?", "{shown}");
    assert_eq!(
        answered(&ran, "part/manufacturer").map(|(value, by, _)| (value, by)),
        Some(("Exemplar".into(), "person".into()))
    );
    assert_eq!(found(&mut session, "EXR-6DBVR"), ["EXR-6DBVR"]);

    let dir = tempfile::tempdir()?;
    let mut session = profiled_session();
    let person = Chooser {
        acts: vec!["leave"],
        ..Chooser::default()
    };
    let ran = made_more(
        datasheet(&dir, "SOT-23-6")?,
        "EXR-6DBVR",
        person,
        vec![maker("m1", "", 0, "")],
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Partial, "{card}\n{}", ran.record);
    assert!(found(&mut session, "EXR-6DBVR").is_empty());
    Ok(())
}

/// A person on fresh settings with one folder of their own, `My parts`,
/// that takes writes: the folder, and where their own library is made.
fn fresh_with_a_folder(dir: &Path) -> Fallible<(Session, PathBuf, PathBuf)> {
    let (mut session, personal) = fresh(dir)?;
    let folder = dir.join("my-parts");
    let created = session.dispatch(json!({"command": "library.source.create", "params": {
        "path": folder.display().to_string(), "name": "My parts"}}));
    assert_eq!(created["ok"], true, "{created}");
    Ok((session, personal, folder))
}

/// Whether `folder` holds any lineage.
fn holds(folder: &Path) -> bool {
    std::fs::read_dir(folder.join("lineages")).is_ok_and(|mut d| d.next().is_some())
}

/// The folder card offers the person's own library even when another
/// folder takes writes, and the person picks: creating My library is
/// offered first (made on their yes), then each folder, then keeping the
/// part in this project. Their pick is where the part goes, and only
/// there.
#[test]
fn my_library_is_offered_beside_a_folder_that_takes_writes_and_the_person_picks() -> Fallible {
    let dir = tempfile::tempdir()?;
    let sheet = datasheet(&dir, "SOT-23-6")?;
    let allows = vec!["library.source.personal", "library.publish_to_folder"];

    // The first choice, My library: made, and the part is there alone.
    let (mut session, personal, folder) = fresh_with_a_folder(&dir.path().join("a"))?;
    let ran = made(
        sheet.clone(),
        "Exemplar EXR-6DBVR",
        Chooser {
            allows: allows.clone(),
            ..Chooser::default()
        },
        &mut session,
    )?;
    let decided = ran
        .outcome
        .ledger
        .get("part/folder")
        .ok_or("no folder decision")?;
    let offered: Vec<&str> = decided
        .candidates
        .iter()
        .map(|c| c.value.as_str())
        .collect();
    assert_eq!(offered, ["create", "folder:0", "here"], "{}", ran.record);
    assert!(decided.candidates[0].title.contains("My library"));
    assert_eq!(decided.candidates[1].title, "Publish it to My parts");
    assert_eq!(
        decided.answer.as_ref().map(|a| a.value.as_str()),
        Some("create")
    );
    assert!(holds(&personal), "My library holds the part");
    assert!(!holds(&folder), "My parts was not chosen");

    // The folder instead: the part goes there, and My library is not made.
    let (mut session, personal, folder) = fresh_with_a_folder(&dir.path().join("b"))?;
    let ran = made(
        sheet,
        "Exemplar EXR-6DBVR",
        Chooser {
            allows,
            picks: vec![("part/folder", "folder:0")],
            ..Chooser::default()
        },
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    assert!(holds(&folder), "My parts holds the part");
    assert!(!personal.exists(), "My library was not made");

    // Once made, My library is a folder like the others, offered first.
    let sources = session.dispatch(json!({"command": "library.sources", "params": {}}));
    assert_eq!(
        sources["result"]["sources"].as_array().map(Vec::len),
        Some(1),
        "{sources}"
    );
    Ok(())
}

/// A part already published in this project is not made again, and is not
/// a dead end either: the run offers it to a library folder on the same
/// card, asking the model nothing, and publishes it where the person picks.
#[test]
fn a_part_already_published_here_is_offered_to_a_library_folder() -> Fallible {
    let dir = tempfile::tempdir()?;
    let (mut session, personal) = fresh(&dir.path().join("person"))?;
    let sheet = datasheet(&dir, "SOT-23-6")?;
    // Published in the project only: the person kept it out of a folder.
    let ran = made(
        sheet.clone(),
        "Exemplar EXR-6DBVR",
        Chooser {
            picks: vec![("part/folder", "here")],
            ..Chooser::default()
        },
        &mut session,
    )?;
    let (outcome, card) = result(&ran.outcome)?;
    assert_eq!(outcome, Outcome::Made, "{card}\n{}", ran.record);
    assert!(!personal.exists());
    let components = session.engine().project().library.components.len();

    // Again on the same part: found here, offered to their library.
    let again = run_as(
        &bundle()?,
        Chooser {
            allows: vec!["library.source.personal", "library.publish_to_folder"],
            ..Chooser::default()
        },
        sheet,
        "Exemplar EXR-6DBVR",
        Vec::new(),
        &mut session,
    )?;
    let (outcome, card) = result(&again.outcome)?;
    assert_eq!(
        (outcome, card["path"].as_str()),
        (Outcome::Made, Some("reused")),
        "{}",
        again.record
    );
    assert!(again.sent.is_empty() && again.pins_sent.is_empty());
    let cards: Vec<&str> = again.person.shown.iter().map(String::as_str).collect();
    assert_eq!(cards, ["part/folder"], "{}", again.record);
    let End::Ended(ended) = &again.outcome.end else {
        return Err("the run did not end".into());
    };
    assert!(
        ended
            .summary
            .starts_with("EXR-6DBVR is already in this project; in your library folder My library"),
        "{}",
        ended.summary
    );
    assert!(holds(&personal), "My library holds the part");
    assert_eq!(
        session.engine().project().library.components.len(),
        components,
        "nothing was made"
    );
    Ok(())
}

/// Walk both optional paths through the shipped plugin, host, review card
/// and engine, including a standalone project with no schematic block.
#[test]
fn application_and_rating_are_reviewed_with_the_order_code() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("exr6.pdf");
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            "EXR-6 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I COPYRIGHT EXEMPLAR DEVICES",
            "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM ALL DIMENSIONS IN MILLIMETRES",
            "ORDERING INFORMATION EXR-6DBVR SOT-23-6 TAPE AND REEL ORDERABLE PART NUMBERS",
            "Typical application. Connect capacitor C1 between IN and GND on U1. Use the same circuit for this device.",
            "Continuous output current 500 mA for the selected device under recommended operating conditions",
        ]),
    )?;
    let person = Chooser {
        acts: vec!["keep"],
        picks: vec![("part/publish", "keep")],
        ..Chooser::default()
    };
    let mut session = profiled_session();
    let ran = run_as(
        &bundle()?,
        person,
        path.to_string_lossy().into_owned(),
        "Exemplar EXR-6DBVR",
        vec![
            says(
                "a1",
                "find-pages",
                json!({"document":"exr6.pdf","pin_table":1,"drawing":2,"ordering":3,"reference_circuit":4,"ratings":[5]}),
            ),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            pin_rows("ap"),
            says("am", "marking-page", json!({"page":0})),
            says(
                "ab",
                "reference-circuit",
                json!({"quote":"Typical application","anchor_slot":"U1",
            "slots":[{"name":"U1","role":"ic"},{"name":"C1","role":"capacitor"}],
            "topology":[{"from_slot":"U1","from_pin":"IN","to_slot":"C1","to_pin":"*"},
                        {"from_slot":"C1","from_pin":"*","to_slot":"U1","to_pin":"GND"}]}),
            ),
            says(
                "arating",
                "ratings",
                json!({"ratings":[{"field":"Rated current","label":"Continuous output current","meaning":"minimum_rating","page":5,"quote":"Continuous output current 500 mA","value":"500 mA"}]}),
            ),
        ],
        &mut session,
    )?;
    let (_, card) = result(&ran.outcome)?;
    assert_eq!(card["reference_blueprint"]["anchor_slot"], "U1", "{card}");
    assert_eq!(
        answered(&ran, "part.rating.1"),
        Some(("500 mA".into(), "model".into(), true)),
        "{card}"
    );
    assert_eq!(card["published"], false);
    Ok(())
}

/// End-to-end WASM test: AP2112K-3.3TRG1 recovers BOTH fixed nominal 3.3 V
/// (from a multi-column table row with operating conditions) AND 600 mA
/// continuous capability with per-fact citations on the saved Part draft.
#[test]
fn ap2112k_ratings_recover_nominal_voltage_and_current_capability_with_citations() -> Fallible {
    use sparksmith_core::fields::{FieldValue, RatingKind, SpecMeaning};
    use sparksmith_core::library::Definition;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ap2112.pdf");
    std::fs::write(
        &path,
        crate::fixtures::text_pdf(&[
            "AP2112K-3.3TRG1 PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I COPYRIGHT DIODES INCORPORATED",
            "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM ALL DIMENSIONS IN MILLIMETRES",
            "ORDERING INFORMATION AP2112K-3.3TRG1 SOT-23-6 TAPE AND REEL",
            "Recommended Operating Conditions\nContinuous Output Current 600 mA VIN = 4.3 V",
            "Electrical Characteristics\nVOUT Output Voltage AP2112-3.3 VIN = 4.3V, IOUT = 10mA 3.234 3.3 3.366 V\nILIMIT Current Limit VIN = 4.3 V 650 850 mA",
        ]),
    )?;
    let person = Chooser {
        acts: vec!["keep"],
        picks: vec![("part/publish", "keep")],
        ..Chooser::default()
    };
    let mut session = profiled_session();
    let ran = run_as(
        &bundle()?,
        person,
        path.to_string_lossy().into_owned(),
        "Diodes Incorporated AP2112K-3.3TRG1",
        vec![
            says(
                "a1",
                "find-pages",
                json!({"document":"ap2112.pdf","pin_table":1,"drawing":2,"ordering":3,"ratings":[4,5]}),
            ),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            pin_rows("ap"),
            says("am", "marking-page", json!({"page":0})),
            says(
                "arating",
                "ratings",
                json!({
                    "ratings": [
                        {
                            "field": "Output voltage",
                            "label": "Output Voltage",
                            "meaning": "exact_nominal",
                            "kind": "nominal",
                            "page": 5,
                            "location": "Electrical Characteristics",
                            "conditions": ["VIN = 4.3 V", "IOUT = 10 mA"],
                            "quote": "Output Voltage AP2112-3.3 VIN = 4.3V, IOUT = 10mA 3.234 3.3 3.366 V",
                            "value": "3.3 V"
                        },
                        {
                            "field": "Rated current",
                            "label": "Continuous Output Current",
                            "meaning": "minimum_rating",
                            "kind": "capability",
                            "page": 4,
                            "location": "Recommended Operating Conditions",
                            "conditions": ["VIN = 4.3 V"],
                            "quote": "Continuous Output Current 600 mA VIN = 4.3 V",
                            "value": "600 mA"
                        },
                        {
                            "field": "Current limit",
                            "label": "Current Limit",
                            "meaning": "minimum_rating",
                            "kind": "limit",
                            "page": 5,
                            "location": "Electrical Characteristics",
                            "conditions": ["VIN = 4.3 V"],
                            "quote": "Current Limit VIN = 4.3 V 650 850 mA",
                            "value": "650 mA"
                        }
                    ]
                }),
            ),
        ],
        &mut session,
    )?;
    let (_, card) = result(&ran.outcome)?;
    assert_eq!(card["published"], false);
    assert_eq!(
        answered(&ran, "part.rating.1"),
        Some(("3.3 V".into(), "model".into(), true)),
        "{card}"
    );
    assert_eq!(
        answered(&ran, "part.rating.2"),
        Some(("600 mA".into(), "model".into(), true)),
        "{card}"
    );
    let part = session
        .engine()
        .drafts()
        .items
        .iter()
        .find_map(|d| match &d.definition {
            Definition::Part(p) => Some(p.as_ref()),
            _ => None,
        })
        .ok_or("missing Part draft")?;
    assert_eq!(
        part.specs.len(),
        3,
        "expected Vout + Rated current + Current limit"
    );
    let lib = &session.engine().project().library;
    let find_spec = |name: &str| {
        part.specs.iter().find(|s| {
            lib.field_view(s.field)
                .is_some_and(|v| v.field.meta.name == name)
        })
    };
    let vout = find_spec("Output voltage").ok_or("missing Output voltage")?;
    assert_eq!(vout.meaning, SpecMeaning::ExactNominal);
    assert_eq!(vout.kind, Some(RatingKind::Nominal));
    assert_eq!(vout.conditions, vec!["VIN = 4.3 V", "IOUT = 10 mA"]);
    assert_eq!(vout.citation.as_ref().and_then(|c| c.page), Some(5));
    assert!(matches!(&vout.value, FieldValue::Quantity { si, .. } if si.to_string() == "3.3"));

    let iout = find_spec("Rated current").ok_or("missing Rated current")?;
    assert_eq!(iout.kind, Some(RatingKind::Capability));
    assert_eq!(iout.citation.as_ref().and_then(|c| c.page), Some(4));
    assert!(matches!(&iout.value, FieldValue::Quantity { si, .. } if si.to_string() == "0.6"));

    let ilim = find_spec("Current limit").ok_or("missing Current limit")?;
    assert_eq!(ilim.kind, Some(RatingKind::Limit));
    assert_eq!(ilim.citation.as_ref().and_then(|c| c.page), Some(5));
    Ok(())
}

/// Minimal WinAnsi-encoded PDF fixture so `°`, `±`, `µ`, `§` and `–` extract
/// back as exact Unicode characters from `hayro`.
fn winansi_text_pdf(pages: &[&str]) -> Vec<u8> {
    let escape = |line: &str| -> String {
        let mut out = String::with_capacity(line.len());
        for ch in line.chars() {
            match ch {
                '(' => out.push_str("\\("),
                ')' => out.push_str("\\)"),
                '\\' => out.push_str("\\\\"),
                '§' => out.push_str("\\247"),
                '°' => out.push_str("\\260"),
                '±' => out.push_str("\\261"),
                'µ' => out.push_str("\\265"),
                '–' => out.push_str("\\226"),
                c => out.push(c),
            }
        }
        out
    };
    let mut objects: Vec<String> = Vec::new();
    let n = pages.len();
    let kids: Vec<String> = (0..n).map(|k| format!("{} 0 R", 4 + 2 * k)).collect();
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".into());
    objects.push(format!(
        "<< /Type /Pages /Kids [{}] /Count {n} >>",
        kids.join(" ")
    ));
    objects.push(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".into(),
    );
    for (k, text) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {} 0 R /Resources << /Font << /F1 3 0 R >> >> >>",
            5 + 2 * k
        ));
        let lines: Vec<String> = text
            .lines()
            .map(|l| format!("({}) Tj T*", escape(l)))
            .collect();
        let stream = format!("BT /F1 10 Tf 14 TL 36 760 Td {} ET", lines.join(" "));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ));
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (k, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", k + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

/// End-to-end WASM test: LM358DR recovers ranged supply (3–30 V), ranged
/// ambient temperature (0–70 °C), typical GBW (0.7 MHz) and typical slew rate
/// (0.3 V/µs) onto the Part draft instead of leaving Part specs empty.
#[test]
fn lm358dr_ratings_recover_ranged_supply_ambient_and_typical_specs() -> Fallible {
    use sparksmith_core::fields::{FieldValue, RatingKind, SpecMeaning};
    use sparksmith_core::library::Definition;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("lm358.pdf");
    std::fs::write(
        &path,
        winansi_text_pdf(&[
            "LM358DR PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I COPYRIGHT TEXAS INSTRUMENTS",
            "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM ALL DIMENSIONS IN MILLIMETRES",
            "ORDERING INFORMATION LM358DR SOT-23-6 TAPE AND REEL",
            "Recommended Operating Conditions\nVCC Supply voltage 3 30 V\nTA Operating free-air temperature 0 70 °C",
            "Electrical Characteristics\nGBW Gain-bandwidth product TA = 25 °C 0.7 MHz\nSR Slew rate TA = 25 °C 0.3 V/µs",
        ]),
    )?;
    let person = Chooser {
        acts: vec!["keep"],
        picks: vec![("part/publish", "keep")],
        ..Chooser::default()
    };
    let mut session = profiled_session();
    let ran = run_as(
        &bundle()?,
        person,
        path.to_string_lossy().into_owned(),
        "Texas Instruments LM358DR",
        vec![
            says(
                "a1",
                "find-pages",
                json!({"document":"lm358.pdf","pin_table":1,"drawing":2,"ordering":3,"ratings":[4,5]}),
            ),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            pin_rows("ap"),
            says("am", "marking-page", json!({"page":0})),
            says(
                "arating",
                "ratings",
                json!({
                    "ratings": [
                        {
                            "field": "Supply voltage",
                            "label": "Supply voltage",
                            "meaning": "minimum_rating",
                            "kind": "operating_range",
                            "page": 4,
                            "location": "Recommended Operating Conditions",
                            "quote": "Supply voltage 3 30 V",
                            "value": "3–30 V"
                        },
                        {
                            "field": "Operating temperature",
                            "label": "Operating free-air temperature",
                            "meaning": "minimum_rating",
                            "kind": "operating_range",
                            "page": 4,
                            "location": "Recommended Operating Conditions",
                            "quote": "Operating free-air temperature 0 70 °C",
                            "value": "0–70 °C"
                        },
                        {
                            "field": "Gain-bandwidth product",
                            "label": "Gain-bandwidth product",
                            "meaning": "typical",
                            "kind": "typical",
                            "page": 5,
                            "location": "Electrical Characteristics",
                            "conditions": ["TA = 25 °C"],
                            "quote": "Gain-bandwidth product TA = 25 °C 0.7 MHz",
                            "value": "0.7 MHz"
                        },
                        {
                            "field": "Slew rate",
                            "label": "Slew rate",
                            "meaning": "typical",
                            "kind": "typical",
                            "page": 5,
                            "location": "Electrical Characteristics",
                            "conditions": ["TA = 25 °C"],
                            "quote": "Slew rate TA = 25 °C 0.3 V/µs",
                            "value": "0.3 V/µs"
                        }
                    ]
                }),
            ),
        ],
        &mut session,
    )?;
    let (_, card) = result(&ran.outcome)?;
    assert_eq!(card["published"], false);
    let part = session
        .engine()
        .drafts()
        .items
        .iter()
        .find_map(|d| match &d.definition {
            Definition::Part(p) => Some(p.as_ref()),
            _ => None,
        })
        .ok_or("missing Part draft")?;
    assert_eq!(part.specs.len(), 4);
    let lib = &session.engine().project().library;
    let find_spec = |name: &str| {
        part.specs.iter().find(|s| {
            lib.field_view(s.field)
                .is_some_and(|v| v.field.meta.name == name)
        })
    };
    let supply = find_spec("Supply voltage").ok_or("missing Supply voltage")?;
    assert_eq!(supply.kind, Some(RatingKind::OperatingRange));
    assert!(matches!(
        &supply.value,
        FieldValue::Range { min, max } if min.to_string() == "3" && max.to_string() == "30"
    ));
    let temp = find_spec("Operating temperature").ok_or("missing Operating temperature")?;
    assert!(matches!(
        &temp.value,
        FieldValue::Range { min, max } if min.to_string() == "273.15" && max.to_string() == "343.15"
    ));
    let gbw = find_spec("Gain-bandwidth product").ok_or("missing Gain-bandwidth product")?;
    assert_eq!(gbw.meaning, SpecMeaning::Typical);
    assert_eq!(gbw.conditions, vec!["TA = 25 °C"]);
    let sr = find_spec("Slew rate").ok_or("missing Slew rate")?;
    assert_eq!(sr.meaning, SpecMeaning::Typical);
    assert!(matches!(&sr.value, FieldValue::Quantity { si, .. } if si.to_string() == "300000"));
    Ok(())
}

/// End-to-end WASM test: NE555P parses signed ±200 mA output current capability
/// and 4.5–16 V supply with p4 citations kept distinct from the p1 pin table.
#[test]
fn ne555p_ratings_parse_signed_output_current_with_limits_page_distinct_from_pinout() -> Fallible {
    use sparksmith_core::fields::{FieldValue, RatingKind, SpecMeaning};
    use sparksmith_core::library::Definition;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ne555.pdf");
    std::fs::write(
        &path,
        winansi_text_pdf(&[
            "NE555P PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I COPYRIGHT TEXAS INSTRUMENTS",
            "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM ALL DIMENSIONS IN MILLIMETRES",
            "ORDERING INFORMATION NE555P SOT-23-6 TUBE",
            "§5.3 Recommended Operating Conditions\nVCC Supply voltage 4.5 16 V\nIO Output current ±200 mA",
        ]),
    )?;
    let person = Chooser {
        acts: vec!["keep"],
        picks: vec![("part/publish", "keep")],
        ..Chooser::default()
    };
    let mut session = profiled_session();
    let ran = run_as(
        &bundle()?,
        person,
        path.to_string_lossy().into_owned(),
        "Texas Instruments NE555P",
        vec![
            says(
                "a1",
                "find-pages",
                json!({"document":"ne555.pdf","pin_table":1,"drawing":2,"ordering":3,"ratings":[4]}),
            ),
            package("a2", "SOT-23-6"),
            values("a3", 0.95),
            pin_rows("ap"),
            says("am", "marking-page", json!({"page":0})),
            says(
                "arating",
                "ratings",
                json!({
                    "ratings": [
                        {
                            "field": "Supply voltage",
                            "label": "Supply voltage",
                            "meaning": "minimum_rating",
                            "kind": "operating_range",
                            "page": 4,
                            "location": "§5.3",
                            "quote": "Supply voltage 4.5 16 V",
                            "value": "4.5–16 V"
                        },
                        {
                            "field": "Output current",
                            "label": "Output current",
                            "meaning": "minimum_rating",
                            "kind": "capability",
                            "page": 4,
                            "location": "§5.3",
                            "quote": "Output current ±200 mA",
                            "value": "±200 mA"
                        }
                    ]
                }),
            ),
        ],
        &mut session,
    )?;
    let (_, card) = result(&ran.outcome)?;
    assert_eq!(card["published"], false);
    let part = session
        .engine()
        .drafts()
        .items
        .iter()
        .find_map(|d| match &d.definition {
            Definition::Part(p) => Some(p.as_ref()),
            _ => None,
        })
        .ok_or("missing Part draft")?;
    assert_eq!(part.specs.len(), 2);
    let lib = &session.engine().project().library;
    let out_spec = part
        .specs
        .iter()
        .find(|s| {
            lib.field_view(s.field)
                .is_some_and(|v| v.field.meta.name == "Output current")
        })
        .ok_or("missing Output current")?;
    assert_eq!(out_spec.meaning, SpecMeaning::MinimumRating);
    assert_eq!(out_spec.kind, Some(RatingKind::Capability));
    assert_eq!(out_spec.citation.as_ref().and_then(|c| c.page), Some(4));
    assert_eq!(
        out_spec
            .citation
            .as_ref()
            .and_then(|c| c.location.as_deref()),
        Some("§5.3")
    );
    assert!(matches!(
        &out_spec.value,
        FieldValue::Range { min, max } if min.to_string() == "-0.2" && max.to_string() == "0.2"
    ));
    Ok(())
}

/// Regression for RC12 HOLD: inside an ordering table with distinct `Order code`,
/// `Marking`, `Package`, and `Base qty.` columns (plus a scheme legend like
/// `SC6 = SOT23-6L` above the table):
/// - the true order code (`EXR-6DBVR`) auto-settles via `rule:printed-on-page`;
/// - a chip marking (`UL26`) never auto-settles as an MPN — it pauses with
///   `recommended: ""` and offers the corresponding orderable part (`EXR-6DBVR`)
///   citing both fields;
/// - a package designation (`SOT23-6L`) and reel quantity (`3000`) never
///   auto-settle and emit `recommended: ""`.
#[test]
fn ordering_table_non_identity_columns_never_auto_verify_and_markings_resolve_for_review()
-> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ordering-cols.pdf");
    let lines = |first: &[&str], pad: &str| {
        let mut out: Vec<String> = first.iter().map(|s| (*s).to_owned()).collect();
        for _ in 0..8 {
            out.push(pad.to_owned());
        }
        out.join("\n")
    };
    let p1 = lines(
        &[
            "NORTHWIND MICRO EXR-6",
            "PIN TABLE PIN NAME TYPE",
            "1 IN P 2 GND P 3 EN I 4 NC - 5 OUT O 6 FB I",
        ],
        "PIN 1 IN PIN 2 GND PIN 3 EN",
    );
    let p2 = lines(
        &[
            "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH",
            "LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM",
        ],
        "ALL DIMENSIONS IN MILLIMETRES",
    );
    let p3 = lines(
        &[
            "4 Ordering information",
            "Packages",
            "SC6 = SOT23-6L",
            "Table 6. Ordering information",
            "Order code Marking Package Weight Base qty. Delivery mode",
            "EXR-6DBVR UL26 SOT23-6L 16.7 mg 3000 Tape and reel",
            "EXR-6P6 F SOT-666 2.9 mg 3000 Tape and reel",
            "1. The marking code can be rotated by 90 degrees to differentiate assembly location.",
        ],
        "ORDERING DETAILS AND DELIVERY TERMS",
    );
    std::fs::write(&path, crate::fixtures::text_pdf(&[&p1, &p2, &p3]))?;

    // 1. Positive control: true Order code `EXR-6DBVR` auto-settles via rule:printed-on-page.
    let mut session_ok = profiled_session();
    let ok = made(
        path.to_string_lossy().into_owned(),
        "Northwind Micro EXR-6DBVR",
        Chooser::default(),
        &mut session_ok,
    )?;
    assert_eq!(
        answered(&ok, "part/number"),
        Some(("EXR-6DBVR".into(), "rule:printed-on-page".into(), true)),
        "{}",
        ok.record
    );

    // 2. Marking control (`UL26`): never auto-settles; pauses with recommended == ""
    //    and offers the resolved orderable part number `EXR-6DBVR` citing both fields.
    let mut session_mark = profiled_session();
    let mark = made(
        path.to_string_lossy().into_owned(),
        "Northwind Micro UL26",
        Chooser::default(),
        &mut session_mark,
    )?;
    let mark_decide = mark
        .record
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .flat_map(|row| row["requests"].as_array().cloned().unwrap_or_default())
        .find(|r| r["decide"]["decision"]["id"].as_str() == Some("part/number"))
        .ok_or("expected review-only part/number Decide for marking UL26")?;
    assert_eq!(mark_decide["decide"]["recommended"].as_str(), Some(""));
    assert_eq!(
        mark_decide["decide"]["decision"]["candidates"][0]["value"].as_str(),
        Some("EXR-6DBVR")
    );
    assert_ne!(
        answered(&mark, "part/number").map(|(_, by, _)| by),
        Some("rule:printed-on-page".into())
    );

    // 3. Package (`SOT23-6L`, even with legend above table) & quantity (`3000`):
    //    never auto-settle and emit recommended == "".
    for bogus in ["Northwind Micro SOT23-6L", "Northwind Micro 3000"] {
        let mut session_bad = profiled_session();
        let bad = made(
            path.to_string_lossy().into_owned(),
            bogus,
            Chooser::default(),
            &mut session_bad,
        )?;
        let bad_decide = bad
            .record
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .flat_map(|row| row["requests"].as_array().cloned().unwrap_or_default())
            .find(|r| r["decide"]["decision"]["id"].as_str() == Some("part/number"))
            .ok_or_else(|| format!("expected review-only part/number Decide for {bogus}"))?;
        assert_eq!(
            bad_decide["decide"]["recommended"].as_str(),
            Some(""),
            "{bogus}: {}",
            bad.record
        );
        assert_ne!(
            answered(&bad, "part/number").map(|(_, by, _)| by),
            Some("rule:printed-on-page".into()),
            "{bogus}: {}",
            bad.record
        );
    }
    Ok(())
}
