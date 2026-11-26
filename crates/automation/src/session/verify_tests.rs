//! The verifiers on a generated QFN and on lent documents: values that
//! hold, a made wrong exposed pad and land count, and a value on the wrong
//! page.
use super::*;
use crate::session::assist::{Documents, PageImage};
use serde_json::json;
use sparksmith_core::Engine;
use sparksmith_core::library::PadShape;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn call(session: &mut Session, command: &str, mut params: Value) -> Value {
    if command == "library.generate_part"
        && let Some(map) = params.as_object_mut()
    {
        map.insert(
            "expected_revision".into(),
            json!(session.engine().revision()),
        );
    }
    session.dispatch(json!({"command": command, "params": params}))
}

/// A generated QFN-16 3 × 3 mm, 0.5 mm pitch, with its exposed pad: its
/// published footprint revision.
fn qfn(session: &mut Session) -> Fallible<FootprintRef> {
    let made = call(
        session,
        "library.generate_part",
        json!({"generator": "no-lead", "scope": "package", "preset": "no-lead-qfn-16-3x3-0.5"}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let lib = &session.engine().project().library;
    Ok(lib.generated.last().ok_or("a recipe")?.refs()?.footprint)
}

fn rows(reply: &Value) -> Fallible<Vec<Value>> {
    Ok(reply["result"]["rows"]
        .as_array()
        .ok_or_else(|| format!("{reply}"))?
        .clone())
}

#[test]
fn the_lands_hold_what_their_drawing_states_and_a_made_fault_is_told() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let footprint = qfn(&mut session)?;
    let definition = session
        .engine()
        .project()
        .library
        .footprint(footprint)
        .ok_or("the footprint")?
        .definition
        .clone();
    // What the drawing states, read off independently: the preset's name
    // gives 16 lands at 0.5 mm; the exposed pad and row span are measured
    // here from the pad list itself.
    let (pads, exposed) = lands(&definition);
    let exposed = size(exposed.ok_or("an exposed pad")?);
    let xs: Vec<f64> = pads.iter().map(|p| p.position.to_mm_f64()[0]).collect();
    let span =
        xs.iter().copied().fold(f64::MIN, f64::max) - xs.iter().copied().fold(f64::MAX, f64::min);
    let stated = json!({
        "pitch": {"value": 0.5},
        "count": 16,
        "exposed_pad": {"width": exposed[0], "length": exposed[1]},
        "row_span": {"value": span},
    });
    let held = call(
        &mut session,
        "library.compare_lands",
        json!({"footprint": {"revision": footprint}, "stated": stated}),
    );
    assert_eq!(held["result"]["ok"], true, "{held}");
    assert_eq!(rows(&held)?.len(), 4);
    // A drawing that says otherwise: a 0.02 mm smaller exposed pad and 20
    // lands.
    let wrong = json!({
        "count": 20,
        "exposed_pad": {"width": exposed[0] - 0.02, "length": exposed[1] - 0.02, "tolerance": 0.005},
        "pitch": {"value": 0.5},
    });
    let told = call(
        &mut session,
        "library.compare_lands",
        json!({"footprint": {"revision": footprint}, "stated": wrong}),
    );
    assert_eq!(told["result"]["ok"], false, "{told}");
    let by = |what: &str| -> Fallible<Value> {
        rows(&told)?
            .into_iter()
            .find(|r| r["what"] == what)
            .ok_or_else(|| format!("no {what} row").into())
    };
    let pad = by("exposed_pad")?;
    assert_eq!(pad["ok"], false);
    let words = pad["words"].as_str().ok_or("words")?;
    assert!(
        words.starts_with("Exposed pad ") && words.contains(" built, "),
        "{words}"
    );
    assert_eq!(by("count")?["ok"], false);
    assert_eq!(by("count")?["words"], "Lands 16 built, 20 stated");
    assert_eq!(by("pitch")?["ok"], true);
    Ok(())
}

#[test]
fn a_pad_made_wrong_on_a_draft_is_told() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let footprint = qfn(&mut session)?;
    let mut definition = session
        .engine()
        .project()
        .library
        .footprint(footprint)
        .ok_or("the footprint")?
        .definition
        .clone();
    let (pads, _) = lands(&definition);
    let want = size(pads.first().ok_or("a land")?);
    // One terminal land 0.05 mm longer than the others.
    let number = pads.first().map(|p| p.number.clone()).ok_or("a land")?;
    for pad in definition.pads.iter_mut().filter(|p| p.number == number) {
        pad.shape = PadShape::rect_mm([want[0], want[1] + 0.05])?;
    }
    let rows = compare_lands(
        &definition,
        &StatedLands {
            pad: Some(StatedSize {
                width: want[0],
                length: want[1],
                tolerance: Some(0.01),
            }),
            ..StatedLands::default()
        },
    )?;
    let [row] = rows.as_slice() else {
        return Err("one row".into());
    };
    assert!(!row.ok, "{}", row.words);
    assert!(row.built.contains(", "), "both sizes named: {}", row.built);
    Ok(())
}

/// Pages of an original synthetic datasheet.
struct Lent;

impl Documents for Lent {
    fn titles(&self) -> Vec<String> {
        vec!["part.pdf".into()]
    }
    fn text(&mut self, _: &str, pages: &[u32]) -> std::result::Result<String, String> {
        let all = [
            (1, "Ordering information. RGT0016C, 16 pins."),
            (
                2,
                "Land pattern example: exposed pad 1.68 mm square, pitch 0,5 mm.",
            ),
            (3, "Thermal data. Junction to ambient 45.4 C/W."),
        ];
        Ok(all
            .iter()
            .filter(|(n, _)| pages.is_empty() || pages.contains(n))
            .map(|(n, t)| format!("=== page {n} ===\n{t}\n"))
            .collect())
    }
    fn page(&mut self, _: &str, _: u32) -> std::result::Result<PageImage, String> {
        Err("no images".into())
    }
}

fn on_page(session: &mut Session, page: u32, value: f64, unit: Option<&str>) -> Value {
    call(
        session,
        "library.value_on_page",
        json!({"page": page, "value": value, "unit": unit}),
    )
}

#[test]
fn a_value_is_found_on_its_page_and_not_on_another() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    session.attach_documents(Some(Box::new(Lent)));
    let here = on_page(&mut session, 2, 1.68, Some("mm"));
    assert_eq!(here["result"]["found"], true, "{here}");
    let words = here["result"]["matches"][0]["words"]
        .as_str()
        .ok_or("words")?;
    assert!(words.contains("exposed pad 1.68 mm"), "{words}");
    // A decimal comma, and a value without its unit.
    assert_eq!(
        on_page(&mut session, 2, 0.5, Some("mm"))["result"]["found"],
        true
    );
    assert_eq!(
        on_page(&mut session, 3, 45.4, None)["result"]["found"],
        true
    );
    // Cited to the wrong page: not found, and the page that holds it named.
    let wrong = on_page(&mut session, 1, 1.68, Some("mm"));
    assert_eq!(wrong["result"]["found"], false, "{wrong}");
    assert_eq!(wrong["result"]["elsewhere"], json!([2]));
    // Part of another number is not the value: 16 in RGT0016C is not.
    let part = on_page(&mut session, 1, 16.0, None);
    assert_eq!(
        part["result"]["matches"].as_array().map(Vec::len),
        Some(1),
        "{part}"
    );
    // With the wrong unit it is printed but not as cited.
    assert_eq!(
        on_page(&mut session, 2, 1.68, Some("V"))["result"]["found"],
        false
    );
    // A page the document lacks is refused.
    assert_eq!(on_page(&mut session, 9, 1.68, None)["ok"], false);
    Ok(())
}
