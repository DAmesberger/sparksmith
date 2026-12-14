//! The verifiers on a generated QFN and on lent documents: values that
//! hold, a made wrong exposed pad and land count, and a value on the wrong
//! page.
use super::*;
use crate::session::assist::{Documents, PageImage};
use serde_json::json;
use sparksmith_core::Engine;
use sparksmith_core::library::PadShape;
use sparksmith_core::library::lands::{
    ExposedBy, StatedLands, StatedSize, compare, land_size, lands,
};
use sparksmith_core::units::{Length, Nm};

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
    let found = lands(&definition);
    assert_eq!(found.exposed_by, ExposedBy::LargestArea);
    let exposed = land_size(found.exposed.ok_or("an exposed pad")?);
    let xs: Vec<f64> = found
        .terminals
        .iter()
        .map(|p| p.position.to_mm_f64()[0])
        .collect();
    let span =
        xs.iter().copied().fold(f64::MIN, f64::max) - xs.iter().copied().fold(f64::MAX, f64::min);
    let stated = json!({
        // Lengths as a plugin sends them, as text with a unit.
        "pitch": {"value": "500um"},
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
    // The footprint model states no exposed pad kind, so the answer says
    // it was taken by area, and that nothing stated it.
    assert_eq!(held["result"]["exposed_by"], "largest_area", "{held}");
    let why = held["result"]["exposed_words"].as_str().ok_or("words")?;
    assert!(
        why.contains("the largest land") && why.contains("no exposed or thermal pad kind"),
        "{why}"
    );
    // A drawing that says otherwise: a 0.02 mm smaller exposed pad and 20
    // lands.
    let wrong = json!({
        "count": 20,
        "exposed_pad": {"width": exposed[0] - 0.02, "length": exposed[1] - 0.02, "tolerance": "5um"},
        "pitch": {"value": "0.5mm"},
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
    let found = lands(&definition);
    let pads = &found.terminals;
    let want = land_size(pads.first().ok_or("a land")?);
    // One terminal land 0.05 mm longer than the others.
    let number = pads.first().map(|p| p.number.clone()).ok_or("a land")?;
    for pad in definition.pads.iter_mut().filter(|p| p.number == number) {
        pad.shape = PadShape::rect_mm([want[0], want[1] + 0.05])?;
    }
    let compared = compare(
        &definition,
        &StatedLands {
            pad: Some(StatedSize {
                width: Length(Nm::from_mm_f64_rounded(want[0])?),
                length: Length(Nm::from_mm_f64_rounded(want[1])?),
                tolerance: Some(Length(Nm::from_mm_f64_rounded(0.01)?)),
            }),
            ..StatedLands::default()
        },
    )?;
    let [row] = compared.rows.as_slice() else {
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

/// A drawing's dimension table, original and synthetic: min/nom/max
/// columns, the unit only in the heading, and printed ranges.
struct Table;

impl Documents for Table {
    fn titles(&self) -> Vec<String> {
        vec!["drawing.pdf".into()]
    }
    fn text(&mut self, _: &str, pages: &[u32]) -> std::result::Result<String, String> {
        let all = [
            (
                1,
                "Package dimensions (mm)\nDIM MIN NOM MAX\nA 0.80 0.85 0.90\n\
                 D2 1.63 1.68 1.73\nL 0.30–0.50\nb 0.18 - 0.30\ne 0.50 BSC",
            ),
            (2, "Revision history. 3 pages."),
            // A drawing with no text layer.
            (3, ""),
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

#[test]
fn a_value_in_a_min_nom_max_table_or_a_range_is_found_with_its_kind() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    session.attach_documents(Some(Box::new(Table)));
    let kind = |reply: &Value| -> Fallible<(bool, String, String)> {
        let first = &reply["result"]["matches"][0];
        Ok((
            reply["result"]["found"] == true,
            first["kind"].as_str().ok_or(format!("{reply}"))?.to_owned(),
            first["printed"]
                .as_str()
                .ok_or(format!("{reply}"))?
                .to_owned(),
        ))
    };
    // The columns of one row: the unit is in the heading only.
    let row = "1.63 1.68 1.73".to_owned();
    assert_eq!(
        kind(&on_page(&mut session, 1, 1.68, Some("mm")))?,
        (true, "nom".into(), row.clone())
    );
    assert_eq!(
        kind(&on_page(&mut session, 1, 1.63, Some("mm")))?,
        (true, "min".into(), row.clone())
    );
    assert_eq!(
        kind(&on_page(&mut session, 1, 1.73, None))?,
        (true, "max".into(), row.clone())
    );
    assert_eq!(
        kind(&on_page(&mut session, 1, 1.70, Some("mm")))?,
        (true, "in_range".into(), row)
    );
    // Printed ranges, with an en dash and with a spaced hyphen.
    assert_eq!(
        kind(&on_page(&mut session, 1, 0.4, Some("mm")))?,
        (true, "in_range".into(), "0.30–0.50".into())
    );
    assert_eq!(
        kind(&on_page(&mut session, 1, 0.18, None))?,
        (true, "min".into(), "0.18 - 0.30".into())
    );
    // 0.5 is the end of L's range and, alone, e: each with its kind.
    let both = on_page(&mut session, 1, 0.5, None);
    let kinds: Vec<(&str, &str)> = both["result"]["matches"]
        .as_array()
        .ok_or(format!("{both}"))?
        .iter()
        .filter_map(|m| Some((m["kind"].as_str()?, m["printed"].as_str()?)))
        .collect();
    assert_eq!(kinds, [("max", "0.30–0.50"), ("exact", "0.50")], "{both}");
    // Outside every row and range is not found.
    let outside = on_page(&mut session, 1, 1.80, Some("mm"));
    assert_eq!(outside["result"]["found"], false, "{outside}");
    assert_eq!(outside["result"]["matches"], json!([]));
    // A value as a plugin sends it: its digits as text.
    let text = call(
        &mut session,
        "library.value_on_page",
        json!({"page": 1, "value": "1,68", "unit": "mm"}),
    );
    assert_eq!(kind(&text)?.1, "nom", "{text}");
    let junk = call(
        &mut session,
        "library.value_on_page",
        json!({"page": 1, "value": "about 2"}),
    );
    assert_eq!(junk["ok"], false, "{junk}");
    // A unit the page never prints does not hold a row's value.
    assert_eq!(
        on_page(&mut session, 1, 1.68, Some("V"))["result"]["found"],
        false
    );
    Ok(())
}

#[test]
fn a_page_with_no_text_is_unverified_not_wrong() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    session.attach_documents(Some(Box::new(Table)));
    let blank = on_page(&mut session, 3, 1.68, Some("mm"));
    assert_eq!(blank["ok"], true, "{blank}");
    let result = &blank["result"];
    assert_eq!(result["found"], false);
    assert_eq!(result["page_text"], "none");
    assert_eq!(result["page_chars"], 0);
    assert_eq!(result["words"], "page 3 has no text to check against");
    // Not on page 3, so the page that prints it is named.
    assert_eq!(result["elsewhere"], json!([1]));
    // Little text: told apart from a page that has text and lacks it.
    let sparse = on_page(&mut session, 2, 1.68, Some("mm"));
    assert_eq!(sparse["result"]["found"], false, "{sparse}");
    assert_eq!(sparse["result"]["page_text"], "sparse");
    let words = sparse["result"]["words"].as_str().ok_or("words")?;
    assert!(words.contains("unverified, not wrong"), "{words}");
    // Found on a page is found, whatever its length.
    let found = on_page(&mut session, 1, 1.68, Some("mm"));
    assert_eq!(found["result"]["words"], "page 1 prints it", "{found}");
    Ok(())
}

/// The package terminals of a generated QFN-16, in the package's order,
/// read straight from the library: what the pin rows must number.
fn qfn_terminals(session: &mut Session) -> Fallible<(PackageRef, Vec<String>)> {
    qfn(session)?;
    let lib = &session.engine().project().library;
    let package = lib.generated.last().ok_or("a recipe")?.refs()?.package;
    let designations = lib
        .package(package)
        .ok_or("the package")?
        .definition
        .terminals
        .iter()
        .map(|t| t.designation.clone())
        .collect();
    Ok((package, designations))
}

/// An original pinout document numbering `numbers` (row key, number) in
/// one variant, every row a plain digital input.
fn pinout(numbers: &[(&str, &str)]) -> Value {
    let pins: Vec<Value> = numbers
        .iter()
        .map(|(row, number)| {
            json!({"row": row, "number": {"QFN-16": number}, "name": format!("P{row}"),
                "class": "electrical",
                "functions": [{"label": "in", "direction": "input", "signal": "digital"}]})
        })
        .collect();
    json!({
        "format": 1,
        "device": {"name": "Original sensor", "reference": {"title": "Original sensor sheet"}},
        "variants": [{"name": "QFN-16", "terminal_count": numbers.len()}],
        "pins": pins,
    })
}

#[test]
fn pin_rows_are_held_to_the_package_terminals_by_number() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let (package, terminals) = qfn_terminals(&mut session)?;
    assert!(terminals.len() >= 16, "{terminals:?}");
    let keys: Vec<String> = (1..=terminals.len()).map(|k| format!("r{k}")).collect();
    let all: Vec<(&str, &str)> = keys
        .iter()
        .zip(&terminals)
        .map(|(k, n)| (k.as_str(), n.as_str()))
        .collect();
    let held = call(
        &mut session,
        "library.compare_pins",
        json!({"document": pinout(&all), "package": {"revision": package}}),
    );
    assert_eq!(held["result"]["ok"], true, "{held}");
    assert_eq!(held["result"]["terminals"], terminals.len());
    // Made faults: the last terminal's row left out, the first terminal
    // given twice, and a number the package has not.
    let mut wrong = all[..all.len() - 1].to_vec();
    wrong[1].1 = terminals[0].as_str();
    wrong.push(("r99", "99"));
    let told = call(
        &mut session,
        "library.compare_pins",
        json!({"document": pinout(&wrong), "package": {"revision": package}}),
    );
    let result = &told["result"];
    assert_eq!(result["ok"], false, "{told}");
    let last = terminals.last().ok_or("a terminal")?;
    assert_eq!(result["missing"], json!([terminals[1], last]), "{told}");
    assert_eq!(
        result["extra"],
        json!([{"number": "99", "rows": ["r99"]}]),
        "{told}"
    );
    assert_eq!(
        result["duplicated"],
        json!([{"number": terminals[0], "rows": ["r1", "r2"], "names": ["Pr1", "Pr2"]}]),
        "{told}"
    );
    let words: Vec<&str> = result["words"]
        .as_array()
        .ok_or("words")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        words.contains(&"Number 99 (row ‘r99’) is not a terminal of the package."),
        "{words:?}"
    );
    // The working document is read when none is given.
    let doc = pinout(&wrong);
    let mut header = serde_json::Map::new();
    for key in ["format", "device", "variants", "peripherals"] {
        if let Some(v) = doc.get(key)
            && !v.is_null()
        {
            header.insert(key.into(), v.clone());
        }
    }
    let mut params = json!({
        "doc": {"new": true},
        "header": header,
        "pins": {"upsert": doc["pins"]},
    });
    if let Some(rules) = doc.get("rules")
        && rules.is_array()
    {
        params["rules"] = json!({"upsert": rules});
    }
    let edit = call(&mut session, "assist.pinout_edit", params);
    assert_eq!(edit["ok"], true, "{edit}");
    let working = call(
        &mut session,
        "library.compare_pins",
        json!({"package": {"revision": package}}),
    );
    assert_eq!(working["result"]["missing"], result["missing"], "{working}");
    // An unknown variant is refused, naming the ones there are.
    let unknown = call(
        &mut session,
        "library.compare_pins",
        json!({"package": {"revision": package}, "variant": "SOIC-8"}),
    );
    assert_eq!(unknown["ok"], false, "{unknown}");
    Ok(())
}

/// Two pins whose defaults both take SPI1's SCK role, whose capacity the
/// document states.
fn two_on_one_role(capacity: u16) -> Value {
    let row = |row: &str, number: &str| {
        json!({"row": row, "number": {"QFN-4": number}, "name": format!("P{row}"),
        "class": "electrical", "default": "sck",
        "functions": [
            {"label": "gpio", "direction": "input", "signal": "digital"},
            {"label": "sck", "direction": "output", "signal": "digital",
             "drive": "push_pull", "peripheral": "SPI1", "role": "SCK"}
        ]})
    };
    json!({
        "format": 1,
        "device": {"name": "Original bridge", "reference": {"title": "Original bridge sheet"}},
        "variants": [{"name": "QFN-4", "terminal_count": 2}],
        "peripherals": [{"label": "SPI1", "kind": "spi",
            "roles": [{"label": "SCK", "signal": "SCK", "capacity": capacity}]}],
        "pins": [row("a", "1"), row("b", "2")],
    })
}

/// Role capacity needs no entry of its own: the preview's default
/// resolution refuses a second pin on a single-signal role.
#[test]
fn a_second_pin_on_a_single_signal_role_is_refused_by_the_preview() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let preview = |session: &mut Session, capacity: u16| {
        call(
            session,
            "assist.pinout_preview",
            json!({"target": {"target": "new", "name": "Bridge"},
                "document": two_on_one_role(capacity)}),
        )
    };
    let single = preview(&mut session, 1);
    let text = single.to_string();
    assert!(text.contains("function.default_conflict"), "{single}");
    assert!(
        text.contains("has capacity 1 but 2 active functions take it"),
        "{single}"
    );
    // A capacity set to the number of pads lets both through: the fault a
    // plugin's made case finds.
    let wide = preview(&mut session, 3);
    assert!(
        !wide.to_string().contains("function.default_conflict"),
        "{wide}"
    );
    Ok(())
}

#[test]
fn a_number_that_differs_only_in_a_leading_zero_is_named_a_likely_pair() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let (package, terminals) = qfn_terminals(&mut session)?;
    let first = terminals.first().ok_or("a terminal")?.clone();
    assert!(first.chars().all(|c| c.is_ascii_digit()), "{first}");
    let keys: Vec<String> = (1..=terminals.len()).map(|k| format!("r{k}")).collect();
    let padded = format!("0{first}");
    let mut rows: Vec<(&str, &str)> = keys
        .iter()
        .zip(&terminals)
        .map(|(k, n)| (k.as_str(), n.as_str()))
        .collect();
    rows[0].1 = padded.as_str();
    let told = call(
        &mut session,
        "library.compare_pins",
        json!({"document": pinout(&rows), "package": {"revision": package}}),
    );
    let result = &told["result"];
    // Still told as missing and extra: nothing merged.
    assert_eq!(result["ok"], false, "{told}");
    assert_eq!(result["missing"], json!([first]), "{told}");
    assert_eq!(result["extra"][0]["number"], padded, "{told}");
    assert_eq!(
        result["likely"],
        json!([{"terminal": first, "number": padded, "rows": ["r1"]}]),
        "{told}"
    );
    let words = result["words"].to_string();
    assert!(
        words.contains(&format!("may be terminal {first}")),
        "{words}"
    );
    Ok(())
}

/// A comparison with nothing to compare never passes: the lands with no
/// value stated, pin rows with no numbers against a package with no
/// terminals, and copper with no lands on either side. Each is told as
/// nothing compared, so a caller asks rather than takes it as held.
#[test]
fn a_comparison_with_nothing_given_does_not_pass() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let footprint = qfn(&mut session)?;
    let held = call(
        &mut session,
        "library.compare_lands",
        json!({"footprint": {"revision": footprint}, "stated": {}}),
    );
    assert_eq!(held["result"]["ok"], false, "{held}");
    assert!(rows(&held)?.is_empty(), "{held}");
    let empty = sparksmith_core::library::PackageDefinition::default();
    let pins = numbers::compare("none", std::iter::empty(), &empty);
    assert!(!pins.ok, "{pins:?}");
    assert!(
        pins.words.iter().any(|w| w.contains("nothing is compared")),
        "{pins:?}"
    );
    let copper = crate::kicad_models::compare_copper(&[], &[]);
    assert!(!copper.identical, "{:?}", copper.differences);
    Ok(())
}

/// A number two rows give is told with both rows' names, so a caller can
/// tell one row given twice (one name) from two rows that disagree.
#[test]
fn a_number_two_rows_give_is_told_with_their_names() -> Fallible {
    let mut session = Session::fixture(Engine::default());
    let (package, terminals) = qfn_terminals(&mut session)?;
    let mut document = pinout(
        &terminals
            .iter()
            .enumerate()
            .map(|(k, n)| (["r", &k.to_string()].concat(), n.clone()))
            .collect::<Vec<_>>()
            .iter()
            .map(|(r, n)| (r.as_str(), n.as_str()))
            .collect::<Vec<_>>(),
    );
    // One more row, another name, on the first terminal's number.
    let pins = document["pins"].as_array_mut().ok_or("pins")?;
    pins.push(
        json!({"row": "rx", "number": {"QFN-16": terminals[0]}, "name": "GND",
        "class": "electrical",
        "functions": [{"label": "GND", "direction": "power_input", "signal": "power"}]}),
    );
    let held = call(
        &mut session,
        "library.compare_pins",
        json!({"document": document, "package": {"revision": package}}),
    );
    assert_eq!(held["result"]["ok"], false, "{held}");
    let twice = &held["result"]["duplicated"][0];
    assert_eq!(twice["names"], json!(["Pr0", "GND"]), "{held}");
    Ok(())
}
