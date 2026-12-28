use super::*;
use crate::format::{EditorFile, FILE_VERSION};
use crate::{Engine, Query, QueryResult};

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

/// A validated engine over a synthetic project of `parts` parts.
fn engine(parts: usize) -> Result<Engine> {
    Engine::from_file(EditorFile {
        version: FILE_VERSION,
        project: synthetic::project(parts, &crate::NewBoard::fixture())?,
        drafts: Drafts::default(),
    })
}

fn index(parts: usize) -> Result<Index> {
    let engine = engine(parts)?;
    Index::of_project(engine.project(), engine.drafts())
}

fn names(report: &SearchReport) -> Vec<&str> {
    report
        .results
        .iter()
        .map(|h| h.entry.name.as_str())
        .collect()
}

fn search(index: &Index, text: &str) -> std::result::Result<SearchReport, QueryError> {
    let query = index.parse(text)?;
    Ok(index.search(
        &query,
        &CatalogContext::default(),
        SearchOptions {
            limit: MAX_RESULTS,
            offset: 0,
            include_drafts: false,
        },
    ))
}

fn field_id(index: &Index, name: &str) -> Result<DefinitionId> {
    index
        .vocabulary()
        .fields
        .iter()
        .find(|f| f.name == name)
        .map(|f| f.field)
        .ok_or_else(|| Error::NotFound(name.into()))
}

/// The SI value a term reads for one field.
fn reading(term: &Term, field: DefinitionId) -> Option<f64> {
    let tests = match term {
        Term::Value { readings, .. } => readings,
        Term::Field { tests, .. } => tests,
        _ => return None,
    };
    tests
        .iter()
        .find(|t| t.field == field)
        .and_then(|t| match t.test {
            Test::Compare { value, .. } => Some(value),
            _ => None,
        })
}

/// Each term's source range, quotes included, in the order the parser
/// reads the terms, so a filter bar can remove one chip's term.
#[test]
fn term_spans_cover_each_term_and_its_quotes() -> TestResult {
    let text = "res>=10k  \"top side\" 0603 µF";
    let spans = term_spans(text)?;
    let shown: Vec<&str> = spans.iter().filter_map(|r| text.get(r.clone())).collect();
    assert_eq!(shown, vec!["res>=10k", "\"top side\"", "0603", "µF"]);
    assert!(term_spans("\"open").is_err());
    assert!(term_spans("  ")?.is_empty());
    Ok(())
}

#[test]
fn synthetic_project_is_a_valid_document() -> TestResult {
    let engine = engine(24)?;
    assert_eq!(engine.project().library.components.len(), 24);
    let index = Index::of_project(engine.project(), engine.drafts())?;
    assert_eq!(index.entries().len(), 24);
    let names: Vec<&str> = index
        .vocabulary()
        .fields
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["Resistance", "Capacitance", "Max voltage", "Tolerance"]
    );
    Ok(())
}

#[test]
fn bare_values_read_rkm_and_si_text_through_the_fields_own_units() -> TestResult {
    let index = index(24)?;
    let resistance = field_id(&index, "Resistance")?;
    let capacitance = field_id(&index, "Capacitance")?;
    let one = |text: &str| -> std::result::Result<Term, Box<dyn std::error::Error>> {
        let mut query = index.parse(text)?;
        Ok(query.terms.pop().ok_or("no term")?)
    };
    let close = |a: Option<f64>, b: f64| a.is_some_and(|a| (a - b).abs() <= 1e-12 * b.abs());
    for (text, expected) in [
        ("4k7", 4700.0),
        ("4.7k", 4700.0),
        ("4K7", 4700.0),
        ("1R0", 1.0),
        ("2M2", 2.2e6),
        ("0R1", 0.1),
        ("1R0Ω", 1.0),
        ("-4k7", -4700.0),
        ("+4K7Ω", 4700.0),
    ] {
        assert!(close(reading(&one(text)?, resistance), expected), "{text}");
    }
    for (text, expected) in [("100n", 1e-7), ("1u0", 1e-6), ("4n7", 4.7e-9)] {
        assert!(close(reading(&one(text)?, capacitance), expected), "{text}");
    }
    assert_eq!(reading(&one("4k7k")?, resistance), None);
    assert!(index.parse("res:4k7k").is_err());
    assert!(close(reading(&one("4.7k")?, resistance), 4700.0));
    assert!(close(reading(&one("R47")?, resistance), 0.47));
    assert!(close(reading(&one("4R7")?, resistance), 4.7));
    // R is not a capacitance letter, so R47 reads only as a resistance.
    assert_eq!(reading(&one("R47")?, capacitance), None);
    assert!(close(reading(&one("4n7")?, capacitance), 4.7e-9));
    assert!(close(reading(&one("100nF")?, capacitance), 100e-9));
    // Plain numbers and names stay text.
    assert_eq!(
        one("0603")?,
        Term::Text {
            text: "0603".into()
        }
    );
    assert_eq!(
        one("EX-R0603")?,
        Term::Text {
            text: "ex-r0603".into()
        }
    );

    // The invented name happens to contain "4k7"; "4.7k" matches the value
    // only.
    let found = search(&index, "4k7")?;
    assert_eq!(names(&found), ["EX-R0402-4K70-J"]);
    assert_eq!(found.results[0].tier, MatchTier::Substring);
    // The chip shows only the readings that found something.
    let found = search(&index, "10k")?;
    assert_eq!(found.chips, ["Resistance = 10 kΩ or 10k"]);
    let found = search(&index, "4.7k")?;
    assert_eq!(names(&found), ["EX-R0402-4K70-J"]);
    assert_eq!(found.results[0].tier, MatchTier::Field);
    let found = search(&index, "R47")?;
    assert_eq!(names(&found), ["EX-R0603-R470-F"]);
    Ok(())
}

#[test]
fn a_unit_key_refuses_a_bare_multiplier_with_the_dimension_it_lacks() -> TestResult {
    let index = index(24)?;
    let error = index.parse("V>=10k").err().ok_or("V>=10k parsed")?;
    assert_eq!(error.to_string(), "V>=10k: 10 k has no unit of voltage");
    let error = index.parse("V>=10kΩ").err().ok_or("V>=10kΩ parsed")?;
    assert_eq!(error.term, "V>=10kΩ");
    assert!(
        error.message.contains("‘kΩ’ is not a unit of voltage"),
        "{error}"
    );
    // A plain number is in the key's unit; a stated unit of the kind is fine.
    let voltage = field_id(&index, "Max voltage")?;
    for text in ["V>=25", "V>=25V", "V>=0.025kV", "kV>=0.025"] {
        let query = index.parse(text)?;
        assert_eq!(reading(&query.terms[0], voltage), Some(25.0), "{text}");
    }
    let found = search(&index, "V>=25")?;
    assert!(names(&found).iter().all(|n| n.starts_with("EX-C")));
    assert_eq!(found.total, 4, "{:?}", names(&found));
    // The engine reports the same message as a typed error.
    let engine = engine(24)?;
    let error = engine
        .query(Query::Search {
            query: "V>=10k".into(),
            limit: None,
            include_drafts: false,
            filters: Vec::new(),
            natural_language: false,
        })
        .err()
        .ok_or("engine accepted V>=10k")?;
    assert_eq!(error.code(), "invalid_input");
    assert_eq!(error.to_string(), "V>=10k: 10 k has no unit of voltage");
    Ok(())
}

#[test]
fn field_keys_resolve_from_data_and_report_unknown_or_ambiguous_keys() -> TestResult {
    let index = index(24)?;
    let resistance = field_id(&index, "Resistance")?;
    // Exact name, unique prefix and a unit alias all reach the field.
    for text in [
        "resistance>=10k",
        "res>=10k",
        "R>=10kΩ",
        "Ω>=10000",
        "kΩ>=10",
        "ohm>=10kohm",
    ] {
        let query = index.parse(text)?;
        assert_eq!(reading(&query.terms[0], resistance), Some(10e3), "{text}");
    }
    // A unit key refuses the bare multiplier, as for volts; `R` is a unit
    // alias of this data, so it is a unit key even though it also begins
    // the field name.
    for text in ["Ω>=10k", "R>=10k"] {
        let error = index.parse(text).err().ok_or("bare multiplier parsed")?;
        assert_eq!(error.message, "10 k has no unit of resistance", "{text}");
    }
    let error = index.parse("wattage>=1").err().ok_or("unknown key")?;
    assert!(
        error
            .message
            .starts_with("‘wattage’ is not a field or filter"),
        "{error}"
    );
    assert!(error.message.contains("Resistance"));
    assert!(error.message.contains("filters: pkg, has"), "{error}");
    // `kind:component` lists component entries; it is not the source filter.
    assert_eq!(index.parse("kind:component")?.terms, [Term::Components]);
    // `ma` is a prefix of one field only; `t` of none; `c`/`ca` only one.
    assert!(index.parse("ma>=10").is_ok());
    assert!(
        index
            .parse("tag:audio")
            .is_err_and(|e| e.message.contains("reserved"))
    );
    assert!(
        index
            .parse("R>10k..22k")
            .is_err_and(|e| e.message.contains("‘:’"))
    );
    assert!(
        index
            .parse("R>=")
            .is_err_and(|e| e.message.contains("needs a value"))
    );
    assert!(index.parse("\"unclosed").is_err());
    let long = "x ".repeat(MAX_TERMS + 1);
    assert!(
        index
            .parse(&long)
            .is_err_and(|e| e.message.contains("terms"))
    );
    Ok(())
}

/// The synthetic vocabulary with `Max voltage` renamed to `Voltage` and a
/// second field whose name also begins with `R`.
fn renamed_vocabulary(index: &Index) -> Result<Vocabulary> {
    let mut vocabulary = index.vocabulary().clone();
    let mut extra = vocabulary
        .fields
        .iter()
        .find(|f| f.name == "Max voltage")
        .cloned()
        .ok_or_else(|| Error::NotFound("Max voltage".into()))?;
    for field in &mut vocabulary.fields {
        if field.name == "Max voltage" {
            field.name = "Voltage".into();
        }
    }
    extra.name = "Rated power".into();
    extra.field = DefinitionId(u64::MAX);
    vocabulary.fields.push(extra);
    Ok(vocabulary)
}

#[test]
fn unit_keys_do_not_depend_on_which_other_fields_exist() -> TestResult {
    let index = index(24)?;
    let resistance = field_id(&index, "Resistance")?;
    let voltage = field_id(&index, "Max voltage")?;
    let renamed = renamed_vocabulary(&index)?;
    for vocabulary in [index.vocabulary(), &renamed] {
        // `V` and `R` are unit keys whatever the field names are: a field
        // named `Voltage` does not make `V>=10k` mean 10 kV, and `Rated
        // power` does not change how `R` reads.
        let error = parse_query("V>=10k", vocabulary)
            .err()
            .ok_or("V>=10k parsed")?;
        assert_eq!(error.to_string(), "V>=10k: 10 k has no unit of voltage");
        let error = parse_query("R>=10k", vocabulary)
            .err()
            .ok_or("R>=10k parsed")?;
        assert_eq!(error.to_string(), "R>=10k: 10 k has no unit of resistance");
        let query = parse_query("R>=10kΩ", vocabulary)?;
        assert_eq!(reading(&query.terms[0], resistance), Some(10e3));
        let query = parse_query("V>=25", vocabulary)?;
        assert_eq!(reading(&query.terms[0], voltage), Some(25.0));
        // A field-name key reads a bare multiplier in the default unit.
        let query = parse_query("res>=10k", vocabulary)?;
        assert_eq!(reading(&query.terms[0], resistance), Some(10e3));
    }
    // In the renamed data `volt` names the field and `r` is ambiguous.
    let query = parse_query("volt>=10k", &renamed)?;
    assert_eq!(reading(&query.terms[0], voltage), Some(10e3));
    let error = parse_query("r>=1", &renamed).err().ok_or("r>=1 parsed")?;
    assert!(
        error
            .message
            .contains("matches several fields: Rated power, Resistance"),
        "{error}"
    );
    Ok(())
}

#[test]
fn explicit_unit_keys_scale_directly_without_a_default_unit_intermediate() -> TestResult {
    let index = index(6)?;
    let resistance = field_id(&index, "Resistance")?;
    let mut vocabulary = index.vocabulary().clone();
    let kind = vocabulary
        .fields
        .iter_mut()
        .find(|f| f.field == resistance)
        .and_then(|f| f.kind.as_mut())
        .ok_or("no resistance quantity kind")?;
    kind.quantity.units.units = [("X", 1e20), ("Y", 1.0)]
        .into_iter()
        .map(|(symbol, scale)| crate::quantity::UnitOfMeasure {
            symbol: symbol.into(),
            aliases: vec![],
            scale,
            offset: None,
            si_prefixes: true,
        })
        .collect();
    kind.quantity.default_unit = "X".into();
    kind.quantity.units.check()?;
    // 1e90 Y is in range; evaluating it first as X would make 1e110 SI.
    for text in ["Y>=1e90", "Y>=1e90Y", "kY>=1e87", "Y>=1Y0"] {
        let expected = if text == "Y>=1Y0" { 1.0 } else { 1e90 };
        let query = parse_query(text, &vocabulary)?;
        assert_eq!(
            reading(&query.terms[0], resistance),
            Some(expected),
            "{text}"
        );
    }
    for text in ["X>=1e90", "Y>=1e90X", "Y>=10k"] {
        assert!(parse_query(text, &vocabulary).is_err(), "{text}");
    }
    Ok(())
}

#[test]
fn ranges_and_tolerances_mean_meets_not_equals() -> TestResult {
    let index = index(24)?;
    let found = search(&index, "res:4k7..22k")?;
    let mut got = names(&found);
    got.sort_unstable();
    assert_eq!(
        got,
        ["EX-R0402-4K70-J", "EX-R0603-10K0-F", "EX-R0603-22K0-D"]
    );
    // ±0.5 % and ±1 % meet "tol ≤ 1 %"; ±5 % does not.
    // Eight resistors cycle ±1 %, ±5 %, ±0.5 %: three at 1 %, two at 0.5 %.
    let found = search(&index, "tol<=1%")?;
    assert_eq!(found.total, 5);
    for hit in &found.results {
        let tolerance = hit
            .entry
            .fields
            .iter()
            .find(|f| f.label == "Tolerance")
            .ok_or("no tolerance")?;
        assert!(
            matches!(tolerance.value, FieldValue::Tolerance { plus, .. } if plus.to_f64() <= 0.01)
        );
    }
    let tight = search(&index, "tol<1%")?;
    assert_eq!(tight.total, 2);
    assert!(search(&index, "tol:1..2").is_err());
    // Predicates and filters combine with text.
    let found = search(&index, "res>=10k pkg:0603")?;
    let mut got = names(&found);
    got.sort_unstable();
    // 100 kΩ is the only ≥ 10 kΩ part in 0402.
    assert_eq!(
        got,
        ["EX-R0603-10K0-F", "EX-R0603-1M00-J", "EX-R0603-22K0-D"]
    );
    assert_eq!(search(&index, "has:footprint")?.total, 24);
    assert_eq!(search(&index, "missing:mpn")?.total, 24);
    assert_eq!(search(&index, "has:mpn")?.total, 0);
    assert_eq!(search(&index, "src:project hdr")?.total, 8);
    Ok(())
}

#[test]
fn ranking_is_deterministic_and_follows_the_tiers() -> TestResult {
    let engine = engine(24)?;
    let project = engine.project();
    let mut entries = entries(project, engine.drafts());
    let vocabulary = Vocabulary::of(&project.library);
    let forward = Index::new(entries.clone(), vocabulary.clone())?;
    entries.reverse();
    entries.rotate_left(7);
    let shuffled = Index::new(entries, vocabulary)?;
    for text in [
        "ex",
        "ex-r",
        "10k",
        "0603",
        "res>=1k",
        "hdr",
        "capacitor",
        "",
    ] {
        let a = search(&forward, text)?;
        let b = search(&shuffled, text)?;
        assert_eq!(a, b, "{text}");
    }
    // Exact name, then name prefix, then a whole word, then a substring.
    let found = search(&forward, "ex-hdr-1x2-001")?;
    assert_eq!(found.results[0].tier, MatchTier::Exact);
    let found = search(&forward, "EX-HDR")?;
    assert!(found.results.iter().all(|h| h.tier == MatchTier::Prefix));
    assert_eq!(
        names(&found),
        [
            "EX-HDR-1X2-001",
            "EX-HDR-1X2-002",
            "EX-HDR-1X2-003",
            "EX-HDR-1X2-004",
            "EX-HDR-1X2-005",
            "EX-HDR-1X2-006",
            "EX-HDR-1X2-007",
            "EX-HDR-1X2-008"
        ]
    );
    let found = search(&forward, "hdr")?;
    assert!(found.results.iter().all(|h| h.tier == MatchTier::Word));
    let found = search(&forward, "ceramic")?;
    assert!(found.results.iter().all(|h| h.tier == MatchTier::Substring));
    // A name match outranks a field-only match of the same text.
    let found = search(&forward, "10k")?;
    assert_eq!(found.results[0].entry.name, "EX-R0603-10K0-F");
    assert_eq!(found.results[0].tier, MatchTier::Substring);
    // Boosts: used in the project, then favourite, then recent.
    let header = |n: usize| found_lineage(&forward, &format!("EX-HDR-1X2-{n:03}"));
    let context = CatalogContext::of_project(&[header(5)?], &[header(7)?, header(6)?]);
    let query = forward.parse("EX-HDR")?;
    let ranked = forward.search(&query, &context, SearchOptions::default());
    assert_eq!(
        names(&ranked)[..4],
        [
            "EX-HDR-1X2-005",
            "EX-HDR-1X2-007",
            "EX-HDR-1X2-006",
            "EX-HDR-1X2-001"
        ]
    );
    assert!(ranked.results[0].favourite);
    // The limit keeps the same leading order.
    let limited = forward.search(
        &query,
        &context,
        SearchOptions {
            limit: 2,
            offset: 0,
            include_drafts: false,
        },
    );
    assert_eq!(names(&limited), names(&ranked)[..2]);
    assert_eq!(limited.total, 8);
    Ok(())
}

fn found_lineage(index: &Index, name: &str) -> Result<DefinitionId> {
    index
        .entries()
        .iter()
        .find(|e| e.name == name)
        .map(|e| e.lineage)
        .ok_or_else(|| Error::NotFound(name.into()))
}

#[test]
fn facets_come_from_the_fields_the_results_carry() -> TestResult {
    let index = index(24)?;
    let all = index.facets(&index.parse("")?, false);
    assert_eq!(all.total, 24);
    let labels: Vec<&str> = all.fields.iter().map(|f| f.label.as_str()).collect();
    assert_eq!(
        labels,
        ["Capacitance", "Max voltage", "Resistance", "Tolerance"]
    );
    let resistance = &all.fields[2];
    assert_eq!(resistance.entries, 8);
    assert_eq!(resistance.kind.as_deref(), Some("Resistance"));
    assert_eq!(resistance.min.as_deref(), Some("470 mΩ"));
    assert_eq!(resistance.max.as_deref(), Some("1 MΩ"));
    assert_eq!(resistance.values.len(), 8);
    // Equal counts list in text order.
    let packages: Vec<(&str, usize)> = all
        .packages
        .iter()
        .map(|p| (p.text.as_str(), p.count))
        .collect();
    assert_eq!(packages, [("0402", 8), ("0603", 8), ("TH 2.54", 8)]);
    assert_eq!(all.badges.symbol, 24);
    assert_eq!(all.badges.mpn, 0);
    // Headers carry no fields, so a header query offers no field facet.
    let headers = index.facets(&index.parse("hdr")?, false);
    assert_eq!(headers.total, 8);
    assert!(headers.fields.is_empty());
    assert_eq!(headers.packages[0].text, "TH 2.54");
    let resistors = index.facets(&index.parse("R>=1")?, false);
    let labels: Vec<&str> = resistors.fields.iter().map(|f| f.label.as_str()).collect();
    assert_eq!(labels, ["Resistance", "Tolerance"]);
    Ok(())
}

#[test]
fn draft_only_lineages_are_counted_as_hidden_unless_asked_for() -> TestResult {
    use crate::{LibraryCommand, Operation, Outcome};
    let mut engine = engine(3)?;
    let outcome = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "EX-DRAFT-PART".into(),
                ..Default::default()
            },
            definition: crate::library::Definition::empty(DefinitionKind::Component),
        }),
    )?;
    let Outcome::DraftCreated { id } = outcome else {
        return Err("no draft".into());
    };
    let search = |include_drafts| {
        engine.query(Query::Search {
            query: "ex".into(),
            limit: None,
            include_drafts,
            filters: Vec::new(),
            natural_language: false,
        })
    };
    let QueryResult::Search(report) = search(false)? else {
        return Err("not a search report".into());
    };
    assert_eq!(report.total, 3);
    assert_eq!(
        report.hidden,
        [Hidden {
            reason: "unpublished draft".into(),
            count: 1
        }]
    );
    let QueryResult::Search(report) = search(true)? else {
        return Err("not a search report".into());
    };
    let draft = report
        .results
        .iter()
        .find(|h| h.entry.lineage == id)
        .ok_or("draft missing")?;
    assert!(draft.entry.draft && draft.entry.revision.is_none());
    assert!(report.hidden.is_empty());
    Ok(())
}

#[test]
fn inspect_reports_the_latest_revision_and_what_it_pins() -> TestResult {
    let engine = Engine::demo()?;
    let lineage = engine.project().instances[0].component.id;
    let QueryResult::Lineage(report) = engine.query(Query::InspectLineage {
        lineage,
        revision: None,
    })?
    else {
        return Err("not a lineage report".into());
    };
    assert!(report.latest);
    assert_eq!(report.entry.revision, Some(Revision::FIRST));
    assert_eq!(report.entry.used, 2);
    assert_eq!(report.revisions.len(), 1);
    assert_eq!(report.symbols[0].units, ["A"]);
    assert_eq!(report.implementations[0].footprints[0].pads, 2);
    assert!(report.entry.badges.symbol && report.entry.badges.footprint);
    assert!(report.entry.badges.model && !report.entry.badges.mpn);
    let missing = engine.query(Query::InspectLineage {
        lineage,
        revision: Some(Revision(9)),
    });
    assert!(missing.is_err_and(|e| e.code() == "not_found"));
    // Queries leave the document, revision and history unchanged.
    let before = engine.document().clone();
    let revision = engine.revision();
    engine.query(Query::Facets {
        query: "R>=1".into(),
        include_drafts: false,
    })?;
    assert_eq!(engine.document(), &before);
    assert_eq!(engine.revision(), revision);
    assert!(!engine.can_undo());
    Ok(())
}

/// Keystroke-to-results latency of core `search` on 10 k–50 k synthetic
/// entries. Run with
/// `cargo test --release -p sparksmith-core catalog::tests::bench -- --ignored --nocapture`.
/// Target (not a gate): ≤ 10 ms p95 at 50 k entries, warm.
#[test]
#[ignore = "benchmark; run explicitly in release mode"]
fn bench_search_on_synthetic_entries() -> TestResult {
    use std::time::Instant;
    const RUNS: usize = 60;
    let queries = [
        "10k",
        "res>=10k pkg:0603",
        "tol<=1%",
        "ex-c",
        "hdr",
        "4k7",
        "capacitor 50V",
    ];
    for count in [10_000, 50_000] {
        let built = Instant::now();
        let index = synthetic::index(count)?;
        let build = built.elapsed();
        let bytes: usize = index
            .entries
            .iter()
            .map(|e| {
                std::mem::size_of::<CatalogEntry>()
                    + e.name.capacity()
                    + e.description.capacity()
                    + e.packages.iter().map(|p| p.capacity() + 24).sum::<usize>()
                    + e.fields
                        .iter()
                        .map(|f| {
                            std::mem::size_of::<EntryField>()
                                + f.label.capacity()
                                + f.text.capacity()
                        })
                        .sum::<usize>()
            })
            .sum::<usize>()
            + index
                .folded
                .iter()
                .map(|f| {
                    std::mem::size_of::<Folded>()
                        + f.name.capacity()
                        + f.lineage.capacity()
                        + f.other.capacity()
                        + f.fields.capacity()
                        + f.words.iter().map(|w| w.capacity() + 24).sum::<usize>()
                })
                .sum::<usize>();
        println!(
            "entries {count}: index build {:.1} ms, approx. {:.1} MB",
            build.as_secs_f64() * 1e3,
            bytes as f64 / 1e6
        );
        for text in queries {
            let mut times = Vec::with_capacity(RUNS);
            let mut total = 0;
            for _ in 0..RUNS {
                let start = Instant::now();
                let query = index.parse(text)?;
                let report =
                    index.search(&query, &CatalogContext::default(), SearchOptions::default());
                times.push(start.elapsed().as_secs_f64() * 1e3);
                total = report.total;
            }
            times.sort_by(f64::total_cmp);
            let p50 = times[RUNS / 2];
            let p95 = times[RUNS * 95 / 100];
            println!("  {text:<18} matches {total:>6}  p50 {p50:>6.2} ms  p95 {p95:>6.2} ms");
        }
    }
    Ok(())
}

/// A Part entry's rated value under `meets`: decided by `fields::satisfies`,
/// so a rated range must cover the requirement and tolerances of another
/// basis compare as intervals around the Part's nominal.
#[test]
fn part_predicates_are_decided_by_satisfies() {
    use crate::fields::{RatedSpec, ToleranceBasis};
    use crate::ids::{FieldRef, QuantityKindRef};
    let kind = QuantityKindRef::new(DefinitionId(7), Revision::FIRST);
    let field = FieldRef::new(DefinitionId(9), Revision::FIRST);
    let rated = |value: FieldValue, value_type: ValueType, meaning, nominal| EntryField {
        field: field.id,
        label: "Rated".into(),
        text: String::new(),
        value: value.clone(),
        shown: false,
        meaning: Some(meaning),
        rated: Some(RatedReading {
            spec: RatedSpec {
                field,
                value,
                meaning,
                kind: None,
                conditions: Vec::new(),
                citation: None,
            },
            value_type,
            nominal,
        }),
    };
    let test = |test: Test, value_type: ValueType| FieldTest {
        field: field.id,
        test,
        value_type: Some(value_type),
        display: String::new(),
        unitless: false,
    };
    // An operating range of −40 … 125 °C rated as a minimum.
    let range = ValueType::Range { kind };
    let operating = rated(
        FieldValue::Range {
            min: dec(-40.0),
            max: dec(125.0),
        },
        range.clone(),
        SpecMeaning::MinimumRating,
        None,
    );
    let point = |value| test(Test::Compare { op: Op::Eq, value }, range.clone());
    assert!(meets(&operating, &point(25.0)));
    // The literal `≥` rewrite accepted any value below the maximum.
    assert!(!meets(&operating, &point(-50.0)));
    assert!(!meets(&operating, &point(150.0)));
    assert!(meets(
        &operating,
        &test(
            Test::Between {
                min: -20.0,
                max: 85.0
            },
            range.clone()
        )
    ));
    assert!(!meets(
        &operating,
        &test(
            Test::Between {
                min: -55.0,
                max: 85.0
            },
            range.clone()
        )
    ));
    // Explicit comparisons keep their literal meaning.
    assert!(meets(
        &operating,
        &test(
            Test::Compare {
                op: Op::Ge,
                value: -50.0
            },
            range
        )
    ));

    // A ±50 Ω absolute rating on a 10 kΩ Part is ±0.5 %: it meets ±1 %
    // and not ±0.25 %. Compared literally, 50 > 0.01 would refuse it.
    let relative = ValueType::Tolerance {
        basis: ToleranceBasis::Relative,
    };
    let absolute = ValueType::Tolerance {
        basis: ToleranceBasis::Absolute { kind },
    };
    let ohms = |nominal| {
        rated(
            FieldValue::Tolerance {
                minus: dec(50.0),
                plus: dec(50.0),
            },
            absolute.clone(),
            SpecMeaning::MaximumTolerance,
            nominal,
        )
    };
    let percent = |p: f64| {
        test(
            Test::Tolerance {
                op: Op::Eq,
                minus: p,
                plus: p,
            },
            relative.clone(),
        )
    };
    assert!(meets(&ohms(Some(10e3)), &percent(0.01)));
    assert!(!meets(&ohms(Some(10e3)), &percent(0.0025)));
    // Without a nominal the bases cannot be compared: no hit.
    assert!(!meets(&ohms(None), &percent(0.01)));
    // A 25 V minimum rating meets 16 V written with its unit, but a bare
    // value without one names a value, not a rating: `100n` is not "at
    // least 100 nV".
    let quantity = ValueType::Quantity {
        kind,
        min: None,
        max: None,
    };
    let volts = rated(
        FieldValue::Quantity {
            si: dec(25.0),
            display_unit: None,
        },
        quantity.clone(),
        SpecMeaning::MinimumRating,
        None,
    );
    let written = |value, unitless| FieldTest {
        unitless,
        ..test(Test::Compare { op: Op::Eq, value }, quantity.clone())
    };
    assert!(meets(&volts, &written(16.0, false)));
    assert!(!meets(&volts, &written(1e-7, true)));
    // An exact nominal still meets a unitless value equal to it.
    let farads = rated(
        FieldValue::Quantity {
            si: dec(1e-7),
            display_unit: None,
        },
        quantity.clone(),
        SpecMeaning::ExactNominal,
        None,
    );
    assert!(meets(&farads, &written(1e-7, true)));
}

/// An exact decimal from a finite fixture literal.
#[allow(clippy::expect_used)]
pub fn dec(value: f64) -> crate::quantity::Decimal {
    crate::quantity::Decimal::from_f64(value).expect("a finite literal")
}

/// A page past the first [`MAX_RESULTS`] results holds the results ranked
/// there (review, offline registry): paging through every match lists
/// each once, in the order one ranked list gives.
#[test]
fn pages_past_the_result_limit_hold_the_results_ranked_there() -> TestResult {
    let index = index(700)?;
    let query = index.parse("")?;
    let page = |offset: usize, limit: usize| {
        index.search(
            &query,
            &CatalogContext::default(),
            SearchOptions {
                limit,
                offset,
                include_drafts: false,
            },
        )
    };
    let first = page(0, MAX_RESULTS);
    assert!(first.total > MAX_RESULTS, "{} matches", first.total);
    let mut listed: Vec<String> = Vec::new();
    let mut offset = 0;
    while offset < first.total {
        let report = page(offset, 100);
        assert_eq!(report.total, first.total);
        assert!(!report.results.is_empty(), "page at {offset} is empty");
        listed.extend(names(&report).into_iter().map(str::to_owned));
        offset += 100;
    }
    assert_eq!(listed.len(), first.total);
    assert_eq!(listed[..MAX_RESULTS], names(&first)[..]);
    let keys: std::collections::BTreeSet<_> = (0..first.total)
        .flat_map(|o| page(o, 1).results.into_iter().map(|h| h.entry.key()))
        .collect();
    assert_eq!(keys.len(), first.total, "every match once");
    Ok(())
}

/// Run 3, A3: without a unit, a multiplier is read only as the fields that
/// take it bare (the search vocabulary's value slots): "100n" is a
/// capacitance, never 100 nΩ or 100 nW, and "10k" still a resistance.
#[test]
fn a_bare_multiplier_reads_as_the_kinds_that_take_it() -> TestResult {
    let _context = crate::library::standards::Context::fixture()?.enter();
    let index = index(24)?;
    let one = |text: &str| -> std::result::Result<Term, Box<dyn std::error::Error>> {
        index
            .parse(text)?
            .terms
            .into_iter()
            .next()
            .ok_or_else(|| "no term".into())
    };
    let resistance = field_id(&index, "Resistance")?;
    let capacitance = field_id(&index, "Capacitance")?;
    let nano = one("100n")?;
    assert_eq!(reading(&nano, resistance), None, "{nano:?}");
    assert!(reading(&nano, capacitance).is_some_and(|v| (v - 100e-9).abs() < 1e-18));
    if let Ok(power) = field_id(&index, "Rated power") {
        assert_eq!(reading(&nano, power), None, "{nano:?}");
    }
    let kilo = one("10k")?;
    assert_eq!(reading(&kilo, resistance), Some(10e3));
    assert_eq!(reading(&kilo, capacitance), None);
    // With its unit a value is read as written.
    assert!(reading(&one("100nΩ")?, resistance).is_some());
    let found = search(&index, "100n 0603")?;
    assert!(
        names(&found).iter().all(|n| n.starts_with("EX-C")),
        "{:?}",
        names(&found)
    );
    Ok(())
}

/// Helper building a rich realistic catalog with standard fields (including the
/// extended Track 7 fields: Output voltage, On-resistance (RDS(on)), VDS, etc.)
/// for Track 7 Tier-1 golden regression tests.
fn golden_catalog() -> Result<Index> {
    let mut engine = Engine::profiled()?;
    engine.apply(
        engine.revision(),
        crate::Operation::Library(crate::LibraryCommand::ImportStandardFields {}),
    )?;
    let vocabulary = Vocabulary::of(&engine.project().library);
    let fid = |name: &str| -> Result<DefinitionId> {
        vocabulary
            .fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.field)
            .ok_or_else(|| Error::NotFound(name.into()))
    };
    let field_ref = |name: &str| -> Result<crate::ids::FieldRef> {
        Ok(crate::ids::FieldRef::new(fid(name)?, Revision::FIRST))
    };
    let vtype = |name: &str| -> Result<ValueType> {
        vocabulary
            .fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.value_type.clone())
            .ok_or_else(|| Error::NotFound(name.into()))
    };
    let rated_qty = |name: &str, si: f64, text: &str, meaning: SpecMeaning| -> Result<EntryField> {
        let fr = field_ref(name)?;
        let vt = vtype(name)?;
        let val = FieldValue::Quantity {
            si: dec(si),
            display_unit: None,
        };
        Ok(EntryField {
            field: fr.id,
            label: name.into(),
            value: val.clone(),
            text: text.into(),
            shown: true,
            meaning: Some(meaning),
            rated: Some(RatedReading {
                spec: crate::fields::RatedSpec {
                    field: fr,
                    value: val,
                    meaning,
                    kind: None,
                    conditions: Vec::new(),
                    citation: None,
                },
                value_type: vt,
                nominal: None,
            }),
        })
    };
    let rated_tol = |pct: f64, text: &str| -> Result<EntryField> {
        let fr = field_ref("Tolerance")?;
        let vt = vtype("Tolerance")?;
        let val = FieldValue::Tolerance {
            minus: dec(pct),
            plus: dec(pct),
        };
        Ok(EntryField {
            field: fr.id,
            label: "Tolerance".into(),
            value: val.clone(),
            text: text.into(),
            shown: false,
            meaning: Some(SpecMeaning::MaximumTolerance),
            rated: Some(RatedReading {
                spec: crate::fields::RatedSpec {
                    field: fr,
                    value: val,
                    meaning: SpecMeaning::MaximumTolerance,
                    kind: None,
                    conditions: Vec::new(),
                    citation: None,
                },
                value_type: vt,
                nominal: None,
            }),
        })
    };
    let enum_field = |name: &str, choice_label: &str| -> Result<EntryField> {
        let fr = field_ref(name)?;
        let vt = vtype(name)?;
        let choice_id = match &vt {
            ValueType::Enum { choices } => choices
                .iter()
                .find(|c| c.label.eq_ignore_ascii_case(choice_label))
                .map(|c| c.id)
                .ok_or_else(|| Error::NotFound(choice_label.into()))?,
            _ => return Err(Error::Invalid(format!("{name} is not an enum"))),
        };
        let val = FieldValue::Enum(choice_id);
        Ok(EntryField {
            field: fr.id,
            label: name.into(),
            value: val.clone(),
            text: choice_label.into(),
            shown: false,
            meaning: Some(SpecMeaning::ExactNominal),
            rated: Some(RatedReading {
                spec: crate::fields::RatedSpec {
                    field: fr,
                    value: val,
                    meaning: SpecMeaning::ExactNominal,
                    kind: None,
                    conditions: Vec::new(),
                    citation: None,
                },
                value_type: vt,
                nominal: None,
            }),
        })
    };

    let full_badges = Badges {
        symbol: true,
        footprint: true,
        model: true,
        mpn: true,
        ..Badges::default()
    };

    let mut next_id = 100u64;
    let mut make_part = |name: &str,
                         mpn: &str,
                         mfr: &str,
                         desc: &str,
                         packages: &[&str],
                         shapes: Vec<PackageShape>,
                         fields: Vec<EntryField>|
     -> CatalogEntry {
        next_id += 1;
        CatalogEntry {
            source: Source::Project,
            kind: DefinitionKind::Part,
            lineage: DefinitionId(next_id),
            revision: Some(Revision::FIRST),
            name: name.into(),
            description: desc.into(),
            draft: false,
            fields,
            packages: packages.iter().map(|s| (*s).to_owned()).collect(),
            badges: full_badges,
            used: 0,
            manufacturer: Some(mfr.into()),
            mpn: Some(mpn.into()),
            implements: None,
            source_lineage: None,
            update: None,
            origin: None,
            shapes,
            generated: None,
            takes: Vec::new(),
            recipe: None,
            fits: Vec::new(),
            reference_blocks: Vec::new(),
            advisory: None,
        }
    };

    let entries = vec![
        // 1. 3.3V 600mA LDO in SOT-23-5 (tight headroom for "500mA", AP2112K-3.3TRG1)
        make_part(
            "AP2112K-3.3 LDO Regulator",
            "AP2112K-3.3TRG1",
            "Diodes Incorporated",
            "3.3 V 600 mA low-dropout linear voltage regulator",
            &["SOT-23-5"],
            vec![PackageShape {
                pins: 5,
                pitch: Some(0.95),
                body: Some([2.9, 1.6, 1.1]),
            }],
            vec![
                rated_qty("Output voltage", 3.3, "3.3 V", SpecMeaning::ExactNominal)?,
                rated_qty("Rated current", 0.6, "600 mA", SpecMeaning::MinimumRating)?,
            ],
        ),
        // 2. 3.3V 5A LDO in SOT-23-5 (oversized rating for "500mA")
        make_part(
            "BIGLDO-3.3 LDO Regulator",
            "BIGLDO-3V3-5A",
            "ExampleSemi",
            "3.3 V 5 A high-current linear voltage regulator",
            &["SOT-23-5"],
            vec![PackageShape {
                pins: 5,
                pitch: Some(0.95),
                body: Some([2.9, 1.6, 1.1]),
            }],
            vec![
                rated_qty("Output voltage", 3.3, "3.3 V", SpecMeaning::ExactNominal)?,
                rated_qty("Rated current", 5.0, "5 A", SpecMeaning::MinimumRating)?,
            ],
        ),
        // 3. N-MOSFET 30V 8mOhm (more headroom below < 20mOhm)
        make_part(
            "N-Channel Power MOSFET 30V",
            "SI2302-LOWR",
            "Vishay",
            "N-Channel enhancement mode MOSFET 30 V 8 mOhm",
            &["SOT-23"],
            vec![PackageShape {
                pins: 3,
                pitch: Some(0.95),
                body: Some([2.9, 1.3, 1.0]),
            }],
            vec![
                rated_qty(
                    "On-resistance (RDS(on))",
                    0.008,
                    "8 mΩ",
                    SpecMeaning::ExactNominal,
                )?,
                rated_qty(
                    "Drain-source voltage (VDS)",
                    30.0,
                    "30 V",
                    SpecMeaning::MinimumRating,
                )?,
            ],
        ),
        // 4. N-MOSFET 30V 19mOhm (less headroom below < 20mOhm)
        make_part(
            "N-Channel Power MOSFET 30V",
            "SI2302-HIGHR",
            "Vishay",
            "N-Channel enhancement mode MOSFET 30 V 19 mOhm",
            &["SOT-23"],
            vec![PackageShape {
                pins: 3,
                pitch: Some(0.95),
                body: Some([2.9, 1.3, 1.0]),
            }],
            vec![
                rated_qty(
                    "On-resistance (RDS(on))",
                    0.019,
                    "19 mΩ",
                    SpecMeaning::ExactNominal,
                )?,
                rated_qty(
                    "Drain-source voltage (VDS)",
                    30.0,
                    "30 V",
                    SpecMeaning::MinimumRating,
                )?,
            ],
        ),
        // 5. USB-C 16-pin receptacle
        make_part(
            "USB-C Receptacle 16-contact",
            "USB4105-GF-A",
            "GCT",
            "USB Type-C receptacle connector, USB 2.0, 16 contacts",
            &["USB-C-SMD"],
            vec![PackageShape {
                pins: 16,
                pitch: Some(0.5),
                body: Some([8.94, 7.35, 3.31]),
            }],
            vec![],
        ),
        // 6. USB-C 24-pin receptacle (should rank below 16-pin for "USB-C 16-pin receptacle")
        make_part(
            "USB-C Receptacle 24-contact",
            "USB4085-GF-A",
            "GCT",
            "USB Type-C receptacle connector, USB 3.2, 24 contacts",
            &["USB-C-SMD"],
            vec![PackageShape {
                pins: 24,
                pitch: Some(0.5),
                body: Some([8.94, 7.35, 3.31]),
            }],
            vec![],
        ),
        // 7. 10uF 0603 X7R 25V capacitor (tight headroom for "16V")
        make_part(
            "MLCC Capacitor 10uF 25V X7R",
            "CL10B106MA8NRNC",
            "Samsung",
            "Ceramic chip capacitor 10 uF 25 V X7R 0603",
            &["0603"],
            vec![PackageShape {
                pins: 2,
                pitch: Some(1.6),
                body: Some([1.6, 0.8, 0.8]),
            }],
            vec![
                rated_qty("Capacitance", 10e-6, "10 µF", SpecMeaning::ExactNominal)?,
                rated_qty("Rated voltage", 25.0, "25 V", SpecMeaning::MinimumRating)?,
                enum_field("Dielectric", "X7R")?,
            ],
        ),
        // 8. 10uF 0603 X7R 250V capacitor (oversized voltage rating for "16V")
        make_part(
            "MLCC Capacitor 10uF 250V X7R",
            "HV10B106M250",
            "Samsung",
            "High voltage ceramic chip capacitor 10 uF 250 V X7R 0603",
            &["0603"],
            vec![PackageShape {
                pins: 2,
                pitch: Some(1.6),
                body: Some([1.6, 0.8, 0.8]),
            }],
            vec![
                rated_qty("Capacitance", 10e-6, "10 µF", SpecMeaning::ExactNominal)?,
                rated_qty("Rated voltage", 250.0, "250 V", SpecMeaning::MinimumRating)?,
                enum_field("Dielectric", "X7R")?,
            ],
        ),
        // 9. 10k 1% 0603 resistor
        make_part(
            "Chip Resistor 10k 1%",
            "RC0603FR-0710KL",
            "Yageo",
            "Thick film chip resistor 10 kOhm 1% 0603",
            &["0603"],
            vec![PackageShape {
                pins: 2,
                pitch: Some(1.6),
                body: Some([1.6, 0.8, 0.45]),
            }],
            vec![
                rated_qty("Resistance", 10e3, "10 kΩ", SpecMeaning::ExactNominal)?,
                rated_tol(0.01, "±1 %")?,
            ],
        ),
        // 10. 0201 resistor labeled "0603 metric" (must NOT match imperial "0603"!)
        make_part(
            "Chip Resistor 1k 0201",
            "RC0201FR-071KL",
            "Yageo",
            "Miniature chip resistor 1 kOhm 0201",
            &["0201 (0603 metric)"],
            vec![PackageShape {
                pins: 2,
                pitch: Some(0.6),
                body: Some([0.6, 0.3, 0.25]),
            }],
            vec![rated_qty(
                "Resistance",
                1e3,
                "1 kΩ",
                SpecMeaning::ExactNominal,
            )?],
        ),
        // 11. Step-down DC-DC converter (found via "buck")
        make_part(
            "TPS54302 Step-Down Converter",
            "TPS54302DDCR",
            "Texas Instruments",
            "28 V 3 A synchronous step-down DC-DC converter",
            &["SOT-23-6"],
            vec![],
            vec![],
        ),
        // 12. Operational amplifier (found via "op-amp")
        make_part(
            "OPA333 Operational Amplifier",
            "OPA333AIDBVR",
            "Texas Instruments",
            "Zero-drift precision operational amplifier in DBV",
            &["SOT-23-5"],
            vec![],
            vec![],
        ),
        // 13. ESD protection diode (found via "TVS")
        make_part(
            "USBLC6-2SC6 ESD Protection",
            "USBLC6-2SC6",
            "STMicroelectronics",
            "Low capacitance ESD protection array for USB lines",
            &["SOT-23-6"],
            vec![],
            vec![],
        ),
        // 14. 100nF C0G capacitor in 1608M (found via "0603" and "NP0")
        make_part(
            "Ceramic Capacitor 100nF C0G",
            "GRM1885C1H104J",
            "Murata",
            "Precision 100 nF C0G ceramic capacitor",
            &["1608M"],
            vec![PackageShape {
                pins: 2,
                pitch: Some(1.6),
                body: Some([1.6, 0.8, 0.8]),
            }],
            vec![
                rated_qty("Capacitance", 100e-9, "100 nF", SpecMeaning::ExactNominal)?,
                enum_field("Dielectric", "C0G")?,
            ],
        ),
    ];

    Index::new(entries, vocabulary)
}

#[test]
fn golden_track7_tier1_smart_parametric_search() -> TestResult {
    let _context = crate::library::standards::Context::fixture()?.enter();
    let idx = golden_catalog()?;

    // 1. "3.3V 500mA LDO SOT-23": AP2112K (600 mA) beats BIGLDO (5 A) via tightness,
    // SOT-23-5 matches SOT-23, and MatchChips explain the match!
    let ldo = search(&idx, "3.3V 500mA LDO SOT-23")?;
    assert_eq!(ldo.results.len(), 2, "{:?}", names(&ldo));
    assert_eq!(ldo.results[0].entry.mpn.as_deref(), Some("AP2112K-3.3TRG1"));
    assert_eq!(ldo.results[1].entry.mpn.as_deref(), Some("BIGLDO-3V3-5A"));
    let chip_labels: Vec<&str> = ldo.results[0]
        .matched
        .iter()
        .map(|c| c.label.as_str())
        .collect();
    assert!(
        chip_labels.iter().any(|c| c.contains("3.3 V")),
        "{chip_labels:?}"
    );
    assert!(
        chip_labels
            .iter()
            .any(|c| c.contains("600 mA") && c.contains("500 mA")),
        "{chip_labels:?}"
    );
    assert!(
        chip_labels.iter().any(|c| c.contains("SOT-23-5")),
        "{chip_labels:?}"
    );

    // 2. "< 20mOhm N-MOSFET 30V": token re-gluing + mOhm case preservation +
    // 8 mOhm beats 19 mOhm via upper-bound headroom bonus!
    let fet = search(&idx, "< 20mOhm N-MOSFET 30V")?;
    assert_eq!(fet.results.len(), 2, "{:?}", names(&fet));
    assert_eq!(fet.results[0].entry.mpn.as_deref(), Some("SI2302-LOWR"));
    assert_eq!(fet.results[1].entry.mpn.as_deref(), Some("SI2302-HIGHR"));

    // Verify m vs M preservation: 20MOhm (20e6 Ω) != 20mOhm (0.02 Ω).
    let q_milli = idx.parse("<20mOhm")?;
    let q_mega = idx.parse("<20MOhm")?;
    let rds_id = field_id(&idx, "On-resistance (RDS(on))")?;
    assert!(
        reading(&q_milli.terms[0], rds_id).is_some_and(|v| (v - 0.020).abs() < 1e-9),
        "{q_milli:?}"
    );
    assert!(
        reading(&q_mega.terms[0], rds_id).is_some_and(|v| (v - 20e6).abs() < 1e-3),
        "{q_mega:?}"
    );

    // 3. "USB-C 16-pin receptacle": 16-pin ranks strictly ahead of 24-pin (soft pin hint).
    let usbc = search(&idx, "USB-C 16-pin receptacle")?;
    assert!(!usbc.results.is_empty(), "expected USB-C hits");
    assert_eq!(usbc.results[0].entry.mpn.as_deref(), Some("USB4105-GF-A"));
    let usbc_spaced = search(&idx, "USB-C 16 pin receptacle")?;
    assert_eq!(
        usbc_spaced.results[0].entry.mpn.as_deref(),
        Some("USB4105-GF-A")
    );

    // 4. "10uF 0603 X7R 16V": bare Enum (X7R) + 25V beats 250V for 16V!
    let cap = search(&idx, "10uF 0603 X7R 16V")?;
    assert_eq!(cap.results.len(), 2, "{:?}", names(&cap));
    assert_eq!(cap.results[0].entry.mpn.as_deref(), Some("CL10B106MA8NRNC"));
    assert_eq!(cap.results[1].entry.mpn.as_deref(), Some("HV10B106M250"));

    // 5. "0603" <-> "1608M" bidirectional package normalization, without matching 0201 ("0603 metric")!
    let pkg_imp = search(&idx, "0603")?;
    let imp_mpns: Vec<Option<&str>> = pkg_imp
        .results
        .iter()
        .map(|h| h.entry.mpn.as_deref())
        .collect();
    assert!(
        imp_mpns.contains(&Some("GRM1885C1H104J")),
        "0603 finds 1608M: {imp_mpns:?}"
    );
    assert!(
        imp_mpns.contains(&Some("RC0603FR-0710KL")),
        "0603 finds 0603: {imp_mpns:?}"
    );
    assert!(
        !imp_mpns.contains(&Some("RC0201FR-071KL")),
        "imperial 0603 must not match 0201 (0603 metric): {imp_mpns:?}"
    );
    let pkg_met = search(&idx, "1608M")?;
    let met_mpns: Vec<Option<&str>> = pkg_met
        .results
        .iter()
        .map(|h| h.entry.mpn.as_deref())
        .collect();
    assert!(
        met_mpns.contains(&Some("RC0603FR-0710KL")),
        "1608M finds 0603: {met_mpns:?}"
    );
    assert!(
        met_mpns.contains(&Some("GRM1885C1H104J")),
        "1608M finds 1608M: {met_mpns:?}"
    );

    // 6. Ontology synonyms: "buck", "op-amp", "TVS", "decoupling cap", "NP0" -> "C0G".
    assert_eq!(
        search(&idx, "buck")?.results[0].entry.mpn.as_deref(),
        Some("TPS54302DDCR")
    );
    assert_eq!(
        search(&idx, "op-amp")?.results[0].entry.mpn.as_deref(),
        Some("OPA333AIDBVR")
    );
    assert_eq!(
        search(&idx, "TVS")?.results[0].entry.mpn.as_deref(),
        Some("USBLC6-2SC6")
    );
    let decap = search(&idx, "decoupling cap")?;
    assert!(
        decap
            .results
            .iter()
            .any(|h| h.entry.mpn.as_deref() == Some("CL10B106MA8NRNC")),
        "{:?}",
        names(&decap)
    );
    let np0 = search(&idx, "NP0")?;
    assert_eq!(np0.results[0].entry.mpn.as_deref(), Some("GRM1885C1H104J"));

    // 7. Typo recovery: "resister 0603" -> finds chip resistor + did_you_mean!
    let typo = search(&idx, "resister 0603")?;
    assert!(typo.relaxed, "expected relaxed typo fallback");
    assert_eq!(typo.did_you_mean.as_deref(), Some("resistor 0603"));
    assert_eq!(
        typo.results[0].entry.mpn.as_deref(),
        Some("RC0603FR-0710KL")
    );

    // 8. Compact & fuzzy MPN: "AP2112K33" and "AP2112K32" -> "AP2112K-3.3TRG1"!
    let mpn_compact = search(&idx, "AP2112K33")?;
    assert_eq!(
        mpn_compact.results[0].entry.mpn.as_deref(),
        Some("AP2112K-3.3TRG1")
    );
    let mpn_fuzzy = search(&idx, "AP2112K32")?;
    assert_eq!(
        mpn_fuzzy.results[0].entry.mpn.as_deref(),
        Some("AP2112K-3.3TRG1")
    );

    // 9. Bare tolerance "10k 1% 0603" matches the 10k 1% 0603 resistor!
    let tol_q = search(&idx, "10k 1% 0603")?;
    assert_eq!(
        tol_q.results[0].entry.mpn.as_deref(),
        Some("RC0603FR-0710KL")
    );

    Ok(())
}

#[test]
fn golden_order_independent_generic_passives() -> TestResult {
    let _context = crate::library::standards::Context::fixture()?.enter();
    let standards = crate::library::standards::get()?;
    let cap_family = standards
        .generic
        .families
        .iter()
        .find(|f| f.family == generic::GenericFamily::Capacitor)
        .ok_or("capacitor family")?;
    let res_family = standards
        .generic
        .families
        .iter()
        .find(|f| f.family == generic::GenericFamily::Resistor)
        .ok_or("resistor family")?;

    // "10uF 0603 X7R 16V" -> Capacitance + Dielectric + Rated voltage!
    let words1: Vec<&str> = "10uF 0603 X7R 16V".split_whitespace().collect();
    let (bounds1, _) =
        generic::match_bag_of_slots(&standards, cap_family, &words1).ok_or("10uF 0603 X7R 16V")?;
    let vals1: Vec<(&str, &str)> = bounds1
        .iter()
        .filter_map(|(_, b)| match b {
            generic::Bound::Value(v) => Some((v.field.as_str(), v.text.as_str())),
            _ => None,
        })
        .collect();
    assert!(vals1.contains(&("Capacitance", "10 µF")), "{vals1:?}");
    assert!(vals1.contains(&("Dielectric", "X7R")), "{vals1:?}");
    assert!(vals1.contains(&("Rated voltage", "16 V")), "{vals1:?}");

    // "0603 10uF 16V" -> size before value!
    let words2: Vec<&str> = "0603 10uF 16V".split_whitespace().collect();
    let (bounds2, _) =
        generic::match_bag_of_slots(&standards, cap_family, &words2).ok_or("0603 10uF 16V")?;
    let vals2: Vec<(&str, &str)> = bounds2
        .iter()
        .filter_map(|(_, b)| match b {
            generic::Bound::Value(v) => Some((v.field.as_str(), v.text.as_str())),
            _ => None,
        })
        .collect();
    assert!(vals2.contains(&("Capacitance", "10 µF")), "{vals2:?}");
    assert!(vals2.contains(&("Rated voltage", "16 V")), "{vals2:?}");

    // "10k 1% 0603" -> Resistance + Tolerance!
    let words3: Vec<&str> = "10k 1% 0603".split_whitespace().collect();
    let (bounds3, _) =
        generic::match_bag_of_slots(&standards, res_family, &words3).ok_or("10k 1% 0603")?;
    let vals3: Vec<(&str, &str)> = bounds3
        .iter()
        .filter_map(|(_, b)| match b {
            generic::Bound::Value(v) => Some((v.field.as_str(), v.text.as_str())),
            _ => None,
        })
        .collect();
    assert!(vals3.contains(&("Resistance", "10 kΩ")), "{vals3:?}");
    assert!(
        vals3
            .iter()
            .any(|(f, t)| *f == "Tolerance" && t.contains("1")),
        "{vals3:?}"
    );
    Ok(())
}

#[test]
fn cached_catalog_index_reuses_same_arc_across_queries() -> TestResult {
    let eng = engine(12)?;
    let ctx = CatalogContext::default();
    let a = eng.catalog_index(&ctx.sources)?;
    let b = eng.catalog_index(&ctx.sources)?;
    assert!(Arc::ptr_eq(&a, &b), "expected cached Arc<Index> reuse");
    Ok(())
}

#[test]
fn smart_part_capability_badges_parse_compute_filter_and_count() -> TestResult {
    use crate::NewBoard;
    use crate::functions::rules::{PinRule, PinRuleScript};
    use crate::ids::{ContentHash, RuleId};
    use crate::library::port::{
        Keying, MatingPort, PortFrame, PortGender, PortInterface, PortOrigin,
    };
    use crate::library::{SimModelKind, SimModelRef, ThermalSpec};
    use crate::units::Nm;

    // 1. All 13 badges parse from canonical keys and aliases, and round-trip through serde.
    let alias_cases: &[(Badge, &[&str])] = &[
        (Badge::Symbol, &["symbol", "sym"]),
        (Badge::Footprint, &["footprint", "fp"]),
        (Badge::Model, &["3d", "model"]),
        (Badge::Mpn, &["mpn"]),
        (Badge::Pinout, &["pinout", "pins", "pin"]),
        (
            Badge::Blueprint,
            &["blueprint", "blueprints", "bp", "block"],
        ),
        (
            Badge::PinRules,
            &["pin_rules", "pin-rules", "pinrules", "rules"],
        ),
        (
            Badge::MatingPorts,
            &[
                "mating_ports",
                "mating-ports",
                "matingports",
                "ports",
                "port",
            ],
        ),
        (Badge::Spice, &["spice"]),
        (
            Badge::DigitalSim,
            &[
                "digital_sim",
                "digital-sim",
                "digitalsim",
                "digital",
                "verilog",
                "vhdl",
                "verilog_ams",
                "verilog-ams",
            ],
        ),
        (Badge::Ibis, &["ibis"]),
        (
            Badge::Touchstone,
            &["touchstone", "sparam", "s-param", "s_param"],
        ),
        (Badge::Thermal, &["thermal"]),
    ];
    assert_eq!(Badge::ALL.len(), 13);
    assert_eq!(Badge::CORE.len(), 4);
    assert_eq!(Badge::CAPABILITIES.len(), 9);
    for (badge, aliases) in alias_cases {
        assert_eq!(Badge::parse(badge.key()), Some(*badge));
        for alias in *aliases {
            assert_eq!(Badge::parse(alias), Some(*badge), "alias {alias}");
        }
    }

    // 2. Backwards-compatible serde: JSON carrying only the 4 legacy keys defaults the 9 new badges.
    let legacy_badges: Badges =
        serde_json::from_str(r#"{"symbol":true,"footprint":true,"model":false,"mpn":true}"#)?;
    assert!(
        legacy_badges.symbol
            && legacy_badges.footprint
            && !legacy_badges.model
            && legacy_badges.mpn
    );
    assert!(!legacy_badges.pinout && !legacy_badges.spice && !legacy_badges.thermal);
    let legacy_counts: BadgeCounts =
        serde_json::from_str(r#"{"symbol":2,"footprint":2,"model":1,"mpn":0}"#)?;
    assert_eq!(legacy_counts.symbol, 2);
    assert_eq!(legacy_counts.digital_sim, 0);

    // 3. Authoritative derivation from ComponentDefinition + PackageDefinition.ports + reference_blocks.
    let mut project = synthetic::project(3, &NewBoard::fixture())?;
    let comp = project
        .library
        .components
        .get_mut(0)
        .ok_or("missing component 0")?;
    let binding_ref = *comp
        .definition
        .implementations
        .first()
        .ok_or("missing binding")?;
    comp.definition.pin_rules.push(PinRule {
        id: RuleId(900),
        label: "uart_rule".into(),
        script: PinRuleScript {
            source: "true".into(),
        },
        source: None,
    });
    comp.definition.sim_models.push(SimModelRef {
        kind: SimModelKind::Spice,
        asset: ContentHash([1; 32]),
        model_name: "R_MODEL".into(),
        pin_map: Vec::new(),
    });
    comp.definition.sim_models.push(SimModelRef {
        kind: SimModelKind::VerilogAms,
        asset: ContentHash([2; 32]),
        model_name: "R_DIG".into(),
        pin_map: Vec::new(),
    });
    comp.definition.sim_models.push(SimModelRef {
        kind: SimModelKind::Ibis,
        asset: ContentHash([3; 32]),
        model_name: "R_IBIS".into(),
        pin_map: Vec::new(),
    });
    comp.definition.sim_models.push(SimModelRef {
        kind: SimModelKind::Touchstone,
        asset: ContentHash([4; 32]),
        model_name: "R_S2P".into(),
        pin_map: Vec::new(),
    });
    comp.definition.thermal = Some(ThermalSpec {
        tj_max_c: Some(150.0),
        r_theta_ja_c_per_w: Some(45.0),
        ..ThermalSpec::default()
    });
    let rich_name = comp.meta.name.clone();

    let pkg_ref = project
        .library
        .binding(binding_ref)
        .ok_or("missing binding")?
        .definition
        .package;
    let pkg = project
        .library
        .packages
        .iter_mut()
        .find(|p| p.id == pkg_ref.id && p.revision == pkg_ref.revision)
        .ok_or("missing package")?;
    pkg.definition.ports.push(MatingPort {
        name: "io_port".into(),
        frame: PortFrame {
            origin_nm: [Nm::ZERO; 3],
            mating_axis: [0.0, 0.0, 1.0],
            index_axis: [1.0, 0.0, 0.0],
        },
        interface: PortInterface::Custom {
            family: "test_conn".into(),
            gender: PortGender::Female,
            params: BTreeMap::new(),
        },
        keying: Keying::Polarized,
        engagement_nm: Nm::ZERO,
        keepout: None,
        contacts: Vec::new(),
        external: false,
        origin: PortOrigin::Authored,
    });

    // Clear terminals on the 2nd component so `has:pinout` / `missing:pinout` distinguish entries.
    if let Some(second) = project.library.components.get_mut(1) {
        second.definition.terminals.clear();
    }

    let mut derived = entries(&project, &Drafts::default());
    let rich_entry = derived
        .iter_mut()
        .find(|e| e.name == rich_name)
        .ok_or("rich entry missing")?;
    rich_entry
        .reference_blocks
        .push(sparksmith_hub_contract::publish::EntryRef {
            id: sparksmith_hub_contract::publish::EntryId::parse("acme/ref-layout")
                .ok_or("entry id")?,
            version: sparksmith_hub_contract::publish::EntryVersion {
                major: 1,
                minor: 0,
                patch: 0,
            },
        });

    let idx = Index::new(derived, Vocabulary::of(&project.library))?;

    for query in [
        "has:pinout",
        "has:blueprint",
        "has:bp",
        "has:pin-rules",
        "has:rules",
        "has:ports",
        "has:mating_ports",
        "has:spice",
        "has:digital",
        "has:verilog",
        "has:vhdl",
        "has:ibis",
        "has:sparam",
        "has:touchstone",
        "has:thermal",
    ] {
        let hit = search(&idx, query)?;
        assert!(
            hit.results.iter().any(|h| h.entry.name == rich_name),
            "expected rich component to match `{query}`"
        );
    }

    assert_eq!(search(&idx, "missing:pinout")?.total, 1);
    assert_eq!(search(&idx, "has:pin_rules")?.total, 1);
    assert_eq!(search(&idx, "has:blueprint")?.total, 1);
    assert_eq!(search(&idx, "has:spice")?.total, 1);
    assert_eq!(search(&idx, "has:digital_sim")?.total, 1);
    assert_eq!(search(&idx, "has:ibis")?.total, 1);
    assert_eq!(search(&idx, "has:touchstone")?.total, 1);
    assert_eq!(search(&idx, "has:thermal")?.total, 1);

    let facets = idx.facets(&idx.parse("")?, false);
    assert_eq!(facets.badges.pinout, 2);
    assert_eq!(facets.badges.blueprint, 1);
    assert_eq!(facets.badges.pin_rules, 1);
    assert_eq!(facets.badges.spice, 1);
    assert_eq!(facets.badges.digital_sim, 1);
    assert_eq!(facets.badges.ibis, 1);
    assert_eq!(facets.badges.touchstone, 1);
    assert_eq!(facets.badges.thermal, 1);
    assert!(facets.badges.mating_ports >= 1);
    Ok(())
}

/// Build a valid N-pin gull-wing package + footprint + symbol + binding + component set
/// with leads spaced at `pitch_mm` and an envelope of `body_mm`.
#[allow(clippy::too_many_arguments)]
fn build_multi_pin_definitions(
    component_id: DefinitionId,
    symbol_id: DefinitionId,
    package_id: DefinitionId,
    footprint_id: DefinitionId,
    binding_id: DefinitionId,
    revision: Revision,
    component_name: &str,
    package_name: &str,
    pins: u32,
    pitch_mm: f64,
    body_mm: [f64; 3],
) -> Result<Vec<crate::library::DraftEdit>> {
    use crate::functions::{Direction, TerminalFunctions};
    use crate::ids::{FunctionId, PackageTerminalId, PadId, TerminalId};
    use crate::library::{
        BindingDefinition, ComponentDefinition, Definition, DefinitionMeta, DraftEdit,
        FootprintDefinition, ModelPlacement, PackageDefinition, PackageLead, PackageModel,
        PackageTerminal, Pad, Terminal, TerminalClass, TerminalMap,
    };
    use crate::units::{Angle, Nm, PointNm};

    let meta = |name: &str| DefinitionMeta {
        name: name.into(),
        description: String::new(),
        provenance: "test fixture".into(),
    };
    let nm = |mm: f64| Nm::from_mm_f64_rounded(mm).unwrap_or(Nm::ZERO);

    let half_left = pins.div_ceil(2);
    let mut pkg_terminals = Vec::new();
    let mut leads = Vec::new();
    let mut pads = Vec::new();
    let mut comp_terminals = Vec::new();
    let mut mappings = Vec::new();

    for i in 0..pins {
        let num = i + 1;
        let ptid = PackageTerminalId(num);
        let tid = TerminalId(num);
        let fid = FunctionId(pins + num);
        let (x, y) = if i < half_left {
            (
                -1.2,
                (f64::from(i) - f64::from(half_left - 1) / 2.0) * pitch_mm,
            )
        } else {
            let right_idx = i - half_left;
            let right_count = pins - half_left;
            let step = if right_count == 2 && half_left == 3 {
                pitch_mm * 2.0
            } else {
                pitch_mm
            };
            (
                1.2,
                (f64::from(right_idx) - f64::from(right_count.saturating_sub(1)) / 2.0) * step,
            )
        };
        pkg_terminals.push(PackageTerminal {
            id: ptid,
            designation: num.to_string(),
        });
        leads.push(PackageLead {
            terminal: ptid,
            contact: PointNm::from_mm_f64_rounded([x, y])?,
        });
        pads.push(Pad::smd_rect_mm(
            PadId(num),
            ptid,
            num.to_string(),
            [x, y],
            [0.55, 0.80],
        )?);
        comp_terminals.push(Terminal {
            id: tid,
            name: format!("P{num}"),
            class: TerminalClass::Electrical(TerminalFunctions::fixed(fid, Direction::Passive)),
            note: None,
        });
        mappings.push(TerminalMap {
            package_terminal: ptid,
            terminal: tid,
            pin_delay: None,
        });
    }

    let package_ref = PackageRef::new(package_id, revision);
    let footprint_ref = FootprintRef::new(footprint_id, revision);
    let symbol_ref = SymbolRef::new(symbol_id, revision);
    let binding_ref = BindingRef::new(binding_id, revision);

    let package = PackageDefinition {
        next_local: pins + 1,
        terminals: pkg_terminals,
        envelope_nm: body_mm.map(nm),
        max_envelope_nm: None,
        mid_mount_depth_nm: None,
        model: PackageModel::default(),
        placement: ModelPlacement {
            translation_nm: [Nm::ZERO; 3],
            rotation_mdeg: [Angle::ZERO; 3],
        },
        mechanical: None,
        datums: Vec::new(),
        ports: Vec::new(),
        leads,
        joints: None,
    };

    let footprint = FootprintDefinition {
        next_local: pins + 1,
        package: package_ref,
        pads,
        graphics: Vec::new(),
        keepouts: Vec::new(),
        unlanded_terminals: Vec::new(),
        bridges: Vec::new(),
        polarity: None,
        datum: Default::default(),
        defaults: Default::default(),
        source: None,
    };

    let named: Vec<(TerminalId, &str)> = comp_terminals
        .iter()
        .map(|t| (t.id, t.name.as_str()))
        .collect();
    let symbol = crate::library::symbol_blocks::named_block_symbol(component_id, &named)?;

    let binding = BindingDefinition {
        component: component_id,
        package: package_ref,
        mappings,
        footprints: vec![footprint_ref],
        unavailable: Vec::new(),
        swap_groups: Vec::new(),
    };

    let component = ComponentDefinition {
        assembly: Default::default(),
        ties: Default::default(),
        pin_rules: Vec::new(),
        marking: None,
        review: None,
        value_template: None,
        sim_models: Vec::new(),
        thermal: None,
        next_local: pins * 2 + 1,
        designator_prefix: "U".into(),
        terminals: comp_terminals,
        resources: Vec::new(),
        constraints: Vec::new(),
        representations: vec![symbol_ref],
        implementations: vec![binding_ref],
        fields: Vec::new(),
    };

    Ok(vec![
        DraftEdit {
            id: package_id,
            meta: meta(package_name),
            definition: Definition::Package(package),
        },
        DraftEdit {
            id: footprint_id,
            meta: meta(&format!("{component_name} footprint")),
            definition: Definition::Footprint(footprint),
        },
        DraftEdit {
            id: symbol_id,
            meta: meta(&format!("{component_name} symbol")),
            definition: Definition::Symbol(symbol),
        },
        DraftEdit {
            id: binding_id,
            meta: meta(&format!("{component_name} binding")),
            definition: Definition::Binding(binding),
        },
        DraftEdit {
            id: component_id,
            meta: meta(component_name),
            definition: Definition::Component(component),
        },
    ])
}

fn search_with_drafts(
    index: &Index,
    text: &str,
    include_drafts: bool,
) -> std::result::Result<SearchReport, QueryError> {
    let query = index.parse(text)?;
    Ok(index.search(
        &query,
        &CatalogContext::default(),
        SearchOptions {
            limit: MAX_RESULTS,
            offset: 0,
            include_drafts,
        },
    ))
}

/// Regression for jobs/062:
/// Preset creates published Component + Part (`Diodes Incorporated AP2112K-3.3TRG1`),
/// component closure is drafted into r2, then `library.draft_part` with the same
/// manufacturer + MPN (case-insensitive trimmed) reuses the existing Part lineage
/// instead of allocating a duplicate Part ID. Catalog search resolves packages,
/// shapes, and badges cleanly with zero duplicate Part entries and undo/redo intact.
#[test]
fn draft_part_reuses_existing_lineage_and_populates_catalog_for_jobs_062() -> TestResult {
    use crate::Operation;
    use crate::commands::{LibraryCommand, Outcome};
    use crate::library::{Definition, Published};

    let mut project = crate::model::Project::new(&crate::NewBoard::fixture());
    let comp_id = project.allocate_definition()?;
    let sym_id = project.allocate_definition()?;
    let pkg_id = project.allocate_definition()?;
    let fp_id = project.allocate_definition()?;
    let bind_id = project.allocate_definition()?;
    let part_id = project.allocate_definition()?;

    let defs = build_multi_pin_definitions(
        comp_id,
        sym_id,
        pkg_id,
        fp_id,
        bind_id,
        Revision::FIRST,
        "AP2112K-3.3TRG1",
        "SOT25",
        5,
        0.95,
        [3.0, 2.8, 1.1],
    )?;
    for edit in defs {
        match edit.definition {
            Definition::Component(d) => project.library.components.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Symbol(d) => project.library.symbols.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Package(d) => project.library.packages.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Footprint(d) => project.library.footprints.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Binding(d) => project.library.bindings.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            _ => {}
        }
    }
    project.library.parts.push(Published {
        id: part_id,
        revision: Revision::FIRST,
        meta: DefinitionMeta {
            name: "Diodes Incorporated AP2112K-3.3TRG1".into(),
            description: String::new(),
            provenance: "preset".into(),
        },
        definition: PartDefinition {
            manufacturer: "Diodes Incorporated".into(),
            mpn: "AP2112K-3.3TRG1".into(),
            component: ComponentRef::new(comp_id, Revision::FIRST),
            binding: BindingRef::new(bind_id, Revision::FIRST),
            ..PartDefinition::default()
        },
    });

    let mut engine = Engine::from_file(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: Drafts::default(),
    })?;

    // Draft the component closure into r2 (as part-design does).
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftClosure {
            component: ComponentRef::new(comp_id, Revision::FIRST),
        }),
    )?;

    // Call library.draft_part with case/whitespace variants of the same maker + MPN.
    let rev_before_draft_part = engine.revision();
    let outcome = engine.apply(
        rev_before_draft_part,
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_id,
            manufacturer: "  diodes incorporated ".into(),
            mpn: "ap2112k-3.3trg1 ".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?;
    let Outcome::DraftCreated { id: reused_id } = outcome else {
        return Err("expected DraftCreated".into());
    };
    assert_eq!(
        reused_id, part_id,
        "library.draft_part must reuse existing published Part lineage instead of allocating a duplicate"
    );
    let part_draft = engine
        .drafts()
        .get(part_id)
        .ok_or("reused part draft missing")?;
    assert_eq!(part_draft.base, Some(Revision::FIRST));
    let Definition::Part(part_body) = &part_draft.definition else {
        return Err("expected Part draft".into());
    };
    assert_eq!(part_body.component, ComponentRef::new(comp_id, Revision(2)));
    assert_eq!(part_body.binding, BindingRef::new(bind_id, Revision(2)));

    // Calling library.draft_part again updates the draft in place with zero duplicate lineage.
    let outcome2 = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_id,
            manufacturer: "Diodes Incorporated".into(),
            mpn: "AP2112K-3.3TRG1".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?;
    let Outcome::DraftCreated { id: reused_again } = outcome2 else {
        return Err("expected DraftCreated".into());
    };
    assert_eq!(reused_again, part_id);
    assert_eq!(
        engine
            .drafts()
            .items
            .iter()
            .filter(|d| matches!(d.definition, Definition::Part(_)))
            .count(),
        1
    );

    // Catalog search returns exactly ONE Part entry with populated packages/shapes/badges.
    let idx = Index::of_project(engine.project(), engine.drafts())?;
    let all_parts = search_with_drafts(&idx, "kind:part", true)?;
    assert_eq!(all_parts.total, 1, "must have zero duplicate Part lineages");
    let entry = &all_parts.results[0].entry;
    assert_eq!(entry.lineage, part_id);
    assert!(entry.draft);
    assert_eq!(entry.packages, vec!["SOT25".to_string()]);
    assert!(entry.badges.footprint);
    assert!(entry.badges.symbol);
    assert!(entry.badges.model);
    assert!(entry.badges.pinout);
    assert_eq!(entry.shapes.len(), 1);
    assert_eq!(entry.shapes[0].pins, 5);
    assert_eq!(entry.shapes[0].pitch, Some(0.95));

    for query in [
        "kind:part pins=5",
        "kind:part pitch=0.95mm",
        "kind:part pkg:SOT25",
    ] {
        let hit = search_with_drafts(&idx, query, true)?;
        assert_eq!(
            hit.total, 1,
            "expected reused Part to match `{query}`: {hit:?}"
        );
        assert_eq!(hit.results[0].entry.lineage, part_id);
    }

    // Undo/redo round-trip preserves draft state cleanly.
    engine.undo()?;
    engine.undo()?;
    assert!(engine.drafts().get(part_id).is_none());
    engine.redo()?;
    assert!(engine.drafts().get(part_id).is_some());
    Ok(())
}

/// Regression for jobs/003: brand-new unpublished draft Component, draft Binding,
/// draft Package, draft Footprint, and draft Part (`STMicroelectronics USBLC6-2SC6`):
/// catalog search with `include_drafts: true` resolves the draft chain so packages,
/// shapes, badges, and `kind:part pins=6` / `pitch=0.95mm` / `pkg:SOT-23-6` all match
/// the draft Part.
#[test]
fn draft_only_part_resolves_draft_component_package_and_footprint_for_jobs_003() -> TestResult {
    use crate::Operation;
    use crate::commands::{LibraryCommand, Outcome};
    use crate::library::drafts;

    let mut project = crate::model::Project::new(&crate::NewBoard::fixture());
    let comp_id = project.allocate_definition()?;
    let sym_id = project.allocate_definition()?;
    let pkg_id = project.allocate_definition()?;
    let fp_id = project.allocate_definition()?;
    let bind_id = project.allocate_definition()?;

    let mut draft_store = Drafts::default();
    let defs = build_multi_pin_definitions(
        comp_id,
        sym_id,
        pkg_id,
        fp_id,
        bind_id,
        Revision::FIRST,
        "USBLC6-2SC6",
        "SOT-23-6",
        6,
        0.95,
        [2.925, 2.8, 1.175],
    )?;
    for edit in defs {
        drafts::create(
            &mut draft_store,
            &project.library,
            edit.id,
            None,
            edit.meta,
            edit.definition,
        )?;
    }

    let mut engine = Engine::from_file(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: draft_store,
    })?;

    let outcome = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_id,
            manufacturer: "STMicroelectronics".into(),
            mpn: "USBLC6-2SC6".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?;
    let Outcome::DraftCreated { id: part_id } = outcome else {
        return Err("expected DraftCreated".into());
    };

    let idx = Index::of_project(engine.project(), engine.drafts())?;
    let with_drafts = search_with_drafts(&idx, "kind:part", true)?;
    assert_eq!(with_drafts.total, 1);
    let entry = &with_drafts.results[0].entry;
    assert_eq!(entry.lineage, part_id);
    assert!(entry.draft);
    assert_eq!(entry.revision, None);
    assert_eq!(entry.packages, vec!["SOT-23-6".to_string()]);
    assert!(entry.badges.footprint);
    assert!(entry.badges.symbol);
    assert!(entry.badges.model);
    assert!(entry.badges.pinout);
    assert_eq!(entry.shapes.len(), 1);
    assert_eq!(entry.shapes[0].pins, 6);
    assert_eq!(entry.shapes[0].pitch, Some(0.95));

    for query in [
        "kind:part pins=6",
        "kind:part pitch=0.95mm",
        "kind:part pkg:SOT-23-6",
    ] {
        let hit = search_with_drafts(&idx, query, true)?;
        assert_eq!(
            hit.total, 1,
            "expected draft-only Part to match `{query}`: {hit:?}"
        );
        assert_eq!(hit.results[0].entry.lineage, part_id);
    }

    // Without include_drafts, the draft-only Part stays hidden.
    let without_drafts = search_with_drafts(&idx, "kind:part pins=6", false)?;
    assert_eq!(without_drafts.total, 0);
    assert_eq!(without_drafts.hidden.first().map(|h| h.count), Some(1));
    Ok(())
}

#[test]
fn mpn_filter_excludes_generic_component_without_part_and_matches_real_part() -> TestResult {
    use crate::library::drafts;
    use crate::{Engine, LibraryCommand, NewBoard, Operation, Outcome};

    let mut project = Project::new(&NewBoard::fixture());
    let comp_id = project.allocate_definition()?;
    let sym_id = project.allocate_definition()?;
    let pkg_id = project.allocate_definition()?;
    let fp_id = project.allocate_definition()?;
    let bind_id = project.allocate_definition()?;

    let mut draft_store = Drafts::default();
    let defs = build_multi_pin_definitions(
        comp_id,
        sym_id,
        pkg_id,
        fp_id,
        bind_id,
        Revision::FIRST,
        "ULN2803A",
        "SOIC-18",
        18,
        1.27,
        [11.55, 7.5, 2.35],
    )?;
    for edit in defs {
        drafts::create(
            &mut draft_store,
            &project.library,
            edit.id,
            None,
            edit.meta,
            edit.definition,
        )?;
    }

    let mut engine = Engine::from_file(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: draft_store,
    })?;

    // Only a generic Component named "ULN2803A" exists (no Part, mpn: None).
    // Explicit `mpn:ULN2803A` must return 0 matches, while free-text `ULN2803A` finds it.
    let before = Index::of_project(engine.project(), engine.drafts())?;
    let mpn_before = search_with_drafts(&before, "mpn:ULN2803A", true)?;
    assert_eq!(
        mpn_before.total, 0,
        "mpn: filter must not match a generic Component without an MPN: {mpn_before:?}"
    );
    let text_before = search_with_drafts(&before, "ULN2803A", true)?;
    assert_eq!(text_before.total, 1);
    assert_eq!(text_before.results[0].entry.kind, DefinitionKind::Component);
    assert!(!text_before.results[0].entry.badges.mpn);

    // Once a real Part carrying that MPN exists, `mpn:ULN2803A` matches ONLY the Part.
    let outcome = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_id,
            manufacturer: "Texas Instruments".into(),
            mpn: "ULN2803ADWR".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?;
    let Outcome::DraftCreated { id: part_id } = outcome else {
        return Err("expected DraftCreated".into());
    };

    let after = Index::of_project(engine.project(), engine.drafts())?;
    let mpn_after = search_with_drafts(&after, "mpn:ULN2803A", true)?;
    assert_eq!(mpn_after.total, 1);
    assert_eq!(mpn_after.results[0].entry.lineage, part_id);
    assert_eq!(mpn_after.results[0].entry.kind, DefinitionKind::Part);
    assert!(mpn_after.results[0].entry.badges.mpn);
    assert_eq!(
        mpn_after.results[0].entry.mpn.as_deref(),
        Some("ULN2803ADWR")
    );
    Ok(())
}

/// `library.draft_part` reuses an existing Part lineage on the same component
/// and MPN when the manufacturer differs by a corporate suffix (e.g.
/// `"Espressif Systems"` vs `"Espressif"`, `"Diodes Incorporated"` vs
/// `"Diodes"`), while keeping genuinely distinct manufacturers and different
/// MPNs/components as separate Part lineages.
#[test]
fn draft_part_reuses_lineage_across_manufacturer_suffix_aliases_only() -> TestResult {
    use crate::Operation;
    use crate::commands::{LibraryCommand, Outcome};
    use crate::library::{Definition, Published};

    let mut project = crate::model::Project::new(&crate::NewBoard::fixture());
    let comp_a = project.allocate_definition()?;
    let sym_a = project.allocate_definition()?;
    let pkg_a = project.allocate_definition()?;
    let fp_a = project.allocate_definition()?;
    let bind_a = project.allocate_definition()?;
    let part_espressif = project.allocate_definition()?;

    let comp_b = project.allocate_definition()?;
    let sym_b = project.allocate_definition()?;
    let pkg_b = project.allocate_definition()?;
    let fp_b = project.allocate_definition()?;
    let bind_b = project.allocate_definition()?;
    let part_diodes = project.allocate_definition()?;

    let mut add_component = |comp, sym, pkg, fp, bind, name: &str| -> TestResult {
        for edit in build_multi_pin_definitions(
            comp,
            sym,
            pkg,
            fp,
            bind,
            Revision::FIRST,
            name,
            "QFN",
            4,
            0.5,
            [3.0, 3.0, 1.0],
        )? {
            match edit.definition {
                Definition::Component(d) => project.library.components.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: edit.meta,
                    definition: d,
                }),
                Definition::Symbol(d) => project.library.symbols.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: edit.meta,
                    definition: d,
                }),
                Definition::Package(d) => project.library.packages.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: edit.meta,
                    definition: d,
                }),
                Definition::Footprint(d) => project.library.footprints.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: edit.meta,
                    definition: d,
                }),
                Definition::Binding(d) => project.library.bindings.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: edit.meta,
                    definition: d,
                }),
                _ => {}
            }
        }
        Ok(())
    };
    add_component(comp_a, sym_a, pkg_a, fp_a, bind_a, "ESP32-S3-WROOM-1")?;
    add_component(comp_b, sym_b, pkg_b, fp_b, bind_b, "AP2112K-3.3")?;

    project.library.parts.push(Published {
        id: part_espressif,
        revision: Revision::FIRST,
        meta: DefinitionMeta {
            name: "Espressif Systems ESP32-S3-WROOM-1-N16R8".into(),
            description: String::new(),
            provenance: "preset".into(),
        },
        definition: PartDefinition {
            manufacturer: "Espressif Systems".into(),
            mpn: "ESP32-S3-WROOM-1-N16R8".into(),
            component: ComponentRef::new(comp_a, Revision::FIRST),
            binding: BindingRef::new(bind_a, Revision::FIRST),
            ..PartDefinition::default()
        },
    });
    project.library.parts.push(Published {
        id: part_diodes,
        revision: Revision::FIRST,
        meta: DefinitionMeta {
            name: "Diodes Incorporated AP2112K-3.3TRG1".into(),
            description: String::new(),
            provenance: "preset".into(),
        },
        definition: PartDefinition {
            manufacturer: "Diodes Incorporated".into(),
            mpn: "AP2112K-3.3TRG1".into(),
            component: ComponentRef::new(comp_b, Revision::FIRST),
            binding: BindingRef::new(bind_b, Revision::FIRST),
            ..PartDefinition::default()
        },
    });

    let mut engine = Engine::from_file(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: Drafts::default(),
    })?;

    // 1. "Espressif" reuses published "Espressif Systems" on the same component + MPN.
    let Outcome::DraftCreated { id: reused_esp } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_a,
            manufacturer: "Espressif".into(),
            mpn: "ESP32-S3-WROOM-1-N16R8".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for Espressif".into());
    };
    assert_eq!(reused_esp, part_espressif);

    // 2. Subsequent call with full legal name updates the same draft in place.
    let Outcome::DraftCreated { id: reused_esp2 } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_a,
            manufacturer: "Espressif Systems (Shanghai) Co., Ltd.".into(),
            mpn: "ESP32-S3-WROOM-1-N16R8".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for Espressif Systems".into());
    };
    assert_eq!(reused_esp2, part_espressif);

    // 3. "Diodes" reuses published "Diodes Incorporated" on comp_b + AP2112K-3.3TRG1.
    let Outcome::DraftCreated { id: reused_diodes } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_b,
            manufacturer: "Diodes".into(),
            mpn: "AP2112K-3.3TRG1".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for Diodes".into());
    };
    assert_eq!(reused_diodes, part_diodes);

    // 4. Distinct manufacturer on the SAME component + MPN allocates a separate Part.
    let Outcome::DraftCreated { id: distinct_maker } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_b,
            manufacturer: "Onsemi".into(),
            mpn: "AP2112K-3.3TRG1".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for distinct manufacturer".into());
    };
    assert_ne!(distinct_maker, part_diodes);

    // 5. Same manufacturer alias on a DIFFERENT component allocates a separate Part.
    let Outcome::DraftCreated { id: other_comp } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_b,
            manufacturer: "Espressif".into(),
            mpn: "ESP32-S3-WROOM-1-N16R8".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for different component".into());
    };
    assert_ne!(other_comp, part_espressif);

    // 6. Same component + compatible manufacturer but DIFFERENT MPN allocates a separate Part.
    let Outcome::DraftCreated { id: other_mpn } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_a,
            manufacturer: "Espressif".into(),
            mpn: "ESP32-S3-WROOM-1-N8R8".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for different MPN".into());
    };
    assert_ne!(other_mpn, part_espressif);

    Ok(())
}

/// Regression for v0.3.3-rc1 `audit.json`: draft Parts whose generated package
/// is named `"<MPN> package"` must match conventional `pkg:` filters across all
/// 10 audited package families (from preset, provenance, description, or
/// no-preset generator parameters) without cross-matching differing pin counts
/// (e.g. `SOIC-8` vs `SOIC-16`, `SOT23-6L` vs `SOT-666`, `DIP-8` vs `DIP-18`).
#[test]
fn pkg_filter_matches_draft_parts_with_mpn_named_packages_without_false_positives() -> TestResult {
    use crate::library::bundle::{AssetBytes, PackedAsset};
    use crate::library::generated::{
        GeneratedFrom, GeneratedPart, GeneratorParams, GeneratorScope, MODULE_MEDIA_TYPE,
        ParamValue, expand::KeyIds,
    };
    use crate::library::{Definition, Published, drafts};
    use crate::{Engine, LibraryCommand, NewBoard, Operation, Outcome};

    let _context = crate::library::standards::Context::fixture()?.enter();
    let mut project = Project::new(&NewBoard::fixture());
    let dummy_wasm = AssetBytes::from(b"\0asm\x01\0\0\0".to_vec());
    let dummy_module_hash = dummy_wasm.hash();
    project.library.assets.push(PackedAsset {
        hash: dummy_module_hash,
        media_type: MODULE_MEDIA_TYPE.into(),
        data: dummy_wasm,
    });
    let mut draft_store = Drafts::default();

    struct Case<'a> {
        mpn: &'a str,
        mfr: &'a str,
        pins: u32,
        pitch: f64,
        desc: &'a str,
        prov: &'a str,
        gen_id: &'a str,
        preset: Option<&'a str>,
        params: Vec<(&'a str, ParamValue)>,
        must_match: &'a [&'a str],
        must_not_match: &'a [&'a str],
    }

    let cases = [
        Case {
            mpn: "AMS1117-3.3",
            mfr: "AMS",
            pins: 4,
            pitch: 2.3,
            desc: "SOT-223, 3 leads at 2.30 mm and a tab opposite, body 6.50 × 3.50 mm.",
            prov: "Made by the generator ‘Tabbed small-outline and power packages’ from the preset ‘SOT-223’.",
            gen_id: "tabbed",
            preset: Some("SOT-223"),
            params: vec![],
            must_match: &["pkg:SOT-223", "pkg:sot223", "pkg:TO-261"],
            must_not_match: &["pkg:SOT-666", "pkg:SOIC-8"],
        },
        Case {
            mpn: "USBLC6-2SC6",
            mfr: "STMicroelectronics",
            pins: 6,
            pitch: 0.95,
            desc: "SOT 6 leads (3 + 3), 0.95 mm grid, 2.925 × 1.625 mm (customised).",
            prov: "Made by the generator ‘Tabbed small-outline and power packages’ from the preset ‘SOT-23-6’.",
            gen_id: "tabbed",
            preset: Some("SOT-23-6"),
            params: vec![],
            must_match: &["pkg:SOT-23-6", "pkg:SOT23-6L"],
            must_not_match: &["pkg:SOT-666", "pkg:SOT-23-5"],
        },
        Case {
            mpn: "SC0914(7)",
            mfr: "Raspberry Pi",
            pins: 57,
            pitch: 0.4,
            desc: "",
            prov: "Made by the generator ‘No-lead packages (DFN, QFN)’ (no-lead version 10).",
            gen_id: "no-lead",
            preset: None,
            params: vec![
                ("sides", ParamValue::Text("four".into())),
                ("terminals", ParamValue::Int(14)),
                ("terminals_short", ParamValue::Int(14)),
                ("construction", ParamValue::Text("sawn".into())),
            ],
            must_match: &["pkg:QFN-56", "pkg:qfn56", "pkg:VQFN-56"],
            must_not_match: &["pkg:QFN-48", "pkg:DFN-56"],
        },
        Case {
            mpn: "WS2812B-V7",
            mfr: "Worldsemi",
            pins: 4,
            pitch: 3.3,
            desc: "PLCC-4 LED (2 + 2), 3.3 mm grid, 5.0 × 5.0 mm (customised).",
            prov: "Made by the generator ‘Tabbed small-outline and power packages’ from the preset ‘PLCC4 5050 addressable LED (WS2812B)’.",
            gen_id: "tabbed",
            preset: Some("PLCC4 5050 addressable LED (WS2812B)"),
            params: vec![
                ("construction", ParamValue::Text("led_plcc".into())),
                ("leads_s", ParamValue::Int(2)),
                ("leads_n", ParamValue::Int(2)),
            ],
            must_match: &["pkg:5050", "pkg:PLCC-4", "pkg:PLCC4"],
            must_not_match: &["pkg:2020", "pkg:SOT-23"],
        },
        Case {
            mpn: "SN74HC595DR",
            mfr: "Texas Instruments",
            pins: 16,
            pitch: 1.27,
            desc: "Small outline, 16 gull-wing leads at 1.27 mm, body 9.90 × 3.90 mm.",
            prov: "Made by the generator ‘Gull-wing packages’ from the preset ‘SOIC-16 3.9 mm’.",
            gen_id: "gull-wing",
            preset: Some("SOIC-16 3.9 mm"),
            params: vec![],
            must_match: &["pkg:SOIC-16", "pkg:soic16", "pkg:SO-16"],
            must_not_match: &["pkg:SOIC-8", "pkg:SOIC-1"],
        },
        Case {
            mpn: "LM358DR",
            mfr: "Texas Instruments",
            pins: 8,
            pitch: 1.27,
            desc: "SO-8 1.27 mm, 4.905 × 3.895 mm body (customised).",
            prov: "Made by the generator ‘Gull-wing packages’ from the preset ‘SOIC-8 3.9 mm’.",
            gen_id: "gull-wing",
            preset: Some("SOIC-8 3.9 mm"),
            params: vec![],
            must_match: &["pkg:SOIC-8", "pkg:SO-8"],
            must_not_match: &["pkg:SOIC-16"],
        },
        Case {
            mpn: "USBLC6-2P6",
            mfr: "STMicroelectronics",
            pins: 6,
            pitch: 0.5,
            desc: "SOT flat 6 leads (3 + 3), 0.5 mm grid, 1.6 × 1.2 mm (customised).",
            prov: "Made by the generator ‘Tabbed small-outline and power packages’ from the preset ‘SOT-666’.",
            gen_id: "tabbed",
            preset: Some("SOT-666"),
            params: vec![],
            must_match: &["pkg:SOT-666", "pkg:sot666"],
            must_not_match: &["pkg:SOT23-6L", "pkg:SOT-23-6"],
        },
        Case {
            mpn: "AP2112K-3.3TRG1",
            mfr: "Diodes Incorporated",
            pins: 5,
            pitch: 0.95,
            desc: "Diodes AP2112K-3.3: 3.3 V, 600 mA CMOS LDO regulator in Diodes' SOT25 (SOT-23-5).",
            prov: "Made by the generator ‘Tabbed small-outline and power packages’ from the preset ‘3.3 V 600 mA LDO regulator, SOT25 (Diodes AP2112K-3.3)’.",
            gen_id: "tabbed",
            preset: Some("3.3 V 600 mA LDO regulator, SOT25 (Diodes AP2112K-3.3)"),
            params: vec![],
            must_match: &["pkg:SOT-23-5", "pkg:SOT25", "pkg:sot235"],
            must_not_match: &["pkg:SOT-23-6", "pkg:SOT-666"],
        },
        Case {
            mpn: "ULN2803A",
            mfr: "Texas Instruments",
            pins: 18,
            pitch: 2.54,
            desc: "DIP-18, rows 7.62 mm apart, body 23.24 × 7.10 mm (customised).",
            prov: "Made by the generator ‘Through-hole packages’ from the preset ‘DIP-18 300 mil’.",
            gen_id: "tht",
            preset: Some("DIP-18 300 mil"),
            params: vec![],
            must_match: &["pkg:DIP-18", "pkg:dip18"],
            must_not_match: &["pkg:DIP-8", "pkg:DIP-16"],
        },
        Case {
            mpn: "ESP32-S3-WROOM-1-N16R8",
            mfr: "Espressif",
            pins: 41,
            pitch: 1.27,
            desc: "Espressif ESP32-S3-WROOM-1: 18 × 25.5 × 3.1 mm castellated module.",
            prov: "Made by the generator ‘Radio and processor modules’ from the preset ‘ESP32-S3-WROOM-1’.",
            gen_id: "module",
            preset: Some("ESP32-S3-WROOM-1"),
            params: vec![],
            must_match: &["pkg:WROOM", "pkg:ESP32-S3-WROOM-1"],
            must_not_match: &["pkg:SOIC-16"],
        },
    ];

    let mut comp_ids = Vec::new();
    for (case_idx, c) in cases.iter().enumerate() {
        let comp_id = project.allocate_definition()?;
        let sym_id = project.allocate_definition()?;
        let pkg_id = project.allocate_definition()?;
        let fp_id = project.allocate_definition()?;
        let bind_id = project.allocate_definition()?;
        let pkg_name = format!("{} package", c.mpn);
        let defs = build_multi_pin_definitions(
            comp_id,
            sym_id,
            pkg_id,
            fp_id,
            bind_id,
            Revision::FIRST,
            c.mpn,
            &pkg_name,
            c.pins,
            c.pitch,
            [5.0, 5.0, 1.0],
        )?;
        for mut edit in defs {
            edit.meta.description = c.desc.into();
            edit.meta.provenance = c.prov.into();
            // Publish rev 1 (simulating generated base), then open rev 2 draft.
            let rev1_meta = edit.meta.clone();
            let rev1_def = edit.definition.clone();
            match rev1_def {
                Definition::Component(d) => project.library.components.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: rev1_meta,
                    definition: d,
                }),
                Definition::Symbol(d) => project.library.symbols.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: rev1_meta,
                    definition: d,
                }),
                Definition::Package(d) => project.library.packages.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: rev1_meta,
                    definition: d,
                }),
                Definition::Footprint(d) => project.library.footprints.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: rev1_meta,
                    definition: d,
                }),
                Definition::Binding(d) => project.library.bindings.push(Published {
                    id: edit.id,
                    revision: Revision::FIRST,
                    meta: rev1_meta,
                    definition: d,
                }),
                _ => {}
            }
            // Retarget draft rev 2 references to rev 2, mirroring an edited generated draft.
            let r2 = Revision(2);
            match &mut edit.definition {
                Definition::Component(comp) => {
                    comp.representations = vec![SymbolRef::new(sym_id, r2)];
                    comp.implementations = vec![BindingRef::new(bind_id, r2)];
                }
                Definition::Footprint(fp) => fp.package = PackageRef::new(pkg_id, r2),
                Definition::Binding(b) => {
                    b.component = comp_id;
                    b.package = PackageRef::new(pkg_id, r2);
                    b.footprints = vec![FootprintRef::new(fp_id, r2)];
                }
                _ => {}
            }
            drafts::create(
                &mut draft_store,
                &project.library,
                edit.id,
                Some(Revision::FIRST),
                edit.meta,
                edit.definition,
            )?;
        }
        let mut params: GeneratorParams = c
            .params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        params.insert("case_index".into(), ParamValue::Int(case_idx as i64));
        project.library.generated.push(GeneratedPart {
            root: DefinitionRef {
                kind: DefinitionKind::Component,
                id: comp_id,
                revision: Revision::FIRST,
            },
            expansion: vec![
                DefinitionRef {
                    kind: DefinitionKind::Component,
                    id: comp_id,
                    revision: Revision::FIRST,
                },
                DefinitionRef {
                    kind: DefinitionKind::Symbol,
                    id: sym_id,
                    revision: Revision::FIRST,
                },
                DefinitionRef {
                    kind: DefinitionKind::Package,
                    id: pkg_id,
                    revision: Revision::FIRST,
                },
                DefinitionRef {
                    kind: DefinitionKind::Footprint,
                    id: fp_id,
                    revision: Revision::FIRST,
                },
                DefinitionRef {
                    kind: DefinitionKind::Binding,
                    id: bind_id,
                    revision: Revision::FIRST,
                },
            ],
            from: GeneratedFrom {
                generator: c.gen_id.into(),
                version: 1,
                module: dummy_module_hash,
                bundle: None,
                abi: 1,
                scope: GeneratorScope::Component,
                params,
                result: ContentHash([1; 32]),
                ids: KeyIds::default(),
                preset: c.preset.map(str::to_owned),
            },
        });
        comp_ids.push(comp_id);
    }

    let mut engine = Engine::from_file(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: draft_store,
    })?;

    let mut part_ids = Vec::new();
    for (c, comp_id) in cases.iter().zip(comp_ids) {
        let outcome = engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::DraftPart {
                component: comp_id,
                manufacturer: c.mfr.into(),
                mpn: c.mpn.into(),
                binding: None,
                description: None,
                package_code: None,
                datasheet: None,
            }),
        )?;
        let Outcome::DraftCreated { id: part_id } = outcome else {
            return Err("expected DraftCreated".into());
        };
        part_ids.push(part_id);
    }

    let idx = Index::of_project(engine.project(), engine.drafts())?;
    for (c, part_id) in cases.iter().zip(&part_ids) {
        for q in c.must_match {
            let full = format!("kind:part {q}");
            let hit = search_with_drafts(&idx, &full, true)?;
            assert!(
                hit.results.iter().any(|h| h.entry.lineage == *part_id),
                "expected {} ({part_id}) to match `{full}`, got: {:?}",
                c.mpn,
                hit.results
                    .iter()
                    .map(|h| (&h.entry.mpn, &h.entry.packages))
                    .collect::<Vec<_>>()
            );
        }
        for q in c.must_not_match {
            let full = format!("kind:part {q}");
            let hit = search_with_drafts(&idx, &full, true)?;
            assert!(
                !hit.results.iter().any(|h| h.entry.lineage == *part_id),
                "expected {} ({part_id}) NOT to match `{full}`, got packages: {:?}",
                c.mpn,
                hit.results
                    .iter()
                    .find(|h| h.entry.lineage == *part_id)
                    .map(|h| &h.entry.packages)
            );
        }
    }
    Ok(())
}

/// Regression for v0.3.3-rc1 `033/queries.jsonl` + `results.jsonl`: bare text
/// search (exact or compact alphanumeric) matching a `Component` with
/// `badges.mpn == false` and `mpn: None` must NEVER report a `MatchChipKind::Mpn`
/// match reason, while a `Part` carrying that MPN still reports `MatchChipKind::Mpn`.
#[test]
fn bare_text_search_on_component_never_claims_mpn_match_chip() -> TestResult {
    use crate::library::{Definition, Published};
    use crate::{Engine, LibraryCommand, NewBoard, Operation, Outcome};

    let _context = crate::library::standards::Context::fixture()?.enter();
    let mut project = Project::new(&NewBoard::fixture());
    let comp_id = project.allocate_definition()?;
    let sym_id = project.allocate_definition()?;
    let pkg_id = project.allocate_definition()?;
    let fp_id = project.allocate_definition()?;
    let bind_id = project.allocate_definition()?;

    let defs = build_multi_pin_definitions(
        comp_id,
        sym_id,
        pkg_id,
        fp_id,
        bind_id,
        Revision::FIRST,
        "USBLC6-2P6",
        "USBLC6-2P6 package",
        6,
        0.5,
        [1.6, 1.6, 0.535],
    )?;
    for edit in defs {
        match edit.definition {
            Definition::Component(d) => project.library.components.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Symbol(d) => project.library.symbols.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Package(d) => project.library.packages.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Footprint(d) => project.library.footprints.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Binding(d) => project.library.bindings.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            _ => {}
        }
    }

    let mut engine = Engine::from_file(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: Drafts::default(),
    })?;
    let outcome = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_id,
            manufacturer: "STMicroelectronics".into(),
            mpn: "USBLC6-2P6".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )?;
    let Outcome::DraftCreated { id: part_id } = outcome else {
        return Err("expected DraftCreated".into());
    };

    let idx = Index::of_project(engine.project(), engine.drafts())?;
    for query in ["USBLC6-2P6", "USBLC62P6"] {
        // With drafts excluded: only the published Component appears, badges.mpn == false,
        // and it must NEVER emit an Mpn match chip.
        let without_drafts = search_with_drafts(&idx, query, false)?;
        assert_eq!(without_drafts.total, 1, "query `{query}`");
        let comp_hit = &without_drafts.results[0];
        assert_eq!(comp_hit.entry.kind, DefinitionKind::Component);
        assert!(!comp_hit.entry.badges.mpn);
        assert!(
            !comp_hit
                .matched
                .iter()
                .any(|c| c.kind == MatchChipKind::Mpn),
            "Component with badges.mpn == false must not claim MPN match on `{query}`: {:?}",
            comp_hit.matched
        );

        // With drafts included: both Part and Component appear; Part claims Mpn,
        // Component does NOT claim Mpn, and Part ranks above Component.
        let with_drafts = search_with_drafts(&idx, query, true)?;
        assert_eq!(with_drafts.total, 2, "query `{query}`");
        let part_hit = with_drafts
            .results
            .iter()
            .find(|h| h.entry.lineage == part_id)
            .ok_or("missing draft Part")?;
        let comp_hit = with_drafts
            .results
            .iter()
            .find(|h| h.entry.lineage == comp_id)
            .ok_or("missing Component")?;
        assert!(part_hit.entry.badges.mpn);
        assert!(
            part_hit
                .matched
                .iter()
                .any(|c| c.kind == MatchChipKind::Mpn),
            "Part must report Mpn match chip on `{query}`: {:?}",
            part_hit.matched
        );
        assert!(!comp_hit.entry.badges.mpn);
        assert!(
            !comp_hit
                .matched
                .iter()
                .any(|c| c.kind == MatchChipKind::Mpn),
            "Component must NEVER report Mpn match chip on `{query}`: {:?}",
            comp_hit.matched
        );
    }
    Ok(())
}

/// Regression for rank 131: published Part `39@1` with empty specs plus a
/// pending draft Part reusing lineage `39` (`39@2`) that adds a `3.0–3.6 V`
/// Supply voltage spec (on a draft-only field). With `include_drafts: true`,
/// catalog search overlays the pending draft onto lineage `39` so `V:3.3V`,
/// `V:3.0V`, and `V:3.6V` all match without duplicating the lineage; with
/// `include_drafts: false`, the published `39@1` remains unchanged (empty specs)
/// and `V:3.3V` reports the pending draft as hidden.
#[test]
fn include_drafts_overlays_pending_draft_part_specs_onto_published_lineage() -> TestResult {
    use crate::commands::{LibraryCommand, Outcome, PartDatasheet, PrintedRating};
    use crate::fields::{RatingKind, SpecMeaning};
    use crate::library::{Definition, Published};
    use crate::{Operation, Query, QueryResult};

    let mut project = crate::model::Project::new(&crate::NewBoard::fixture());
    let comp_id = project.allocate_definition()?;
    let sym_id = project.allocate_definition()?;
    let pkg_id = project.allocate_definition()?;
    let fp_id = project.allocate_definition()?;
    let bind_id = project.allocate_definition()?;
    let part_id = project.allocate_definition()?;

    for edit in build_multi_pin_definitions(
        comp_id,
        sym_id,
        pkg_id,
        fp_id,
        bind_id,
        Revision::FIRST,
        "ESP32-S3-WROOM-1",
        "Castellated-41",
        41,
        1.27,
        [18.0, 25.5, 3.1],
    )? {
        match edit.definition {
            Definition::Component(d) => project.library.components.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Symbol(d) => project.library.symbols.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Package(d) => project.library.packages.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Footprint(d) => project.library.footprints.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            Definition::Binding(d) => project.library.bindings.push(Published {
                id: edit.id,
                revision: Revision::FIRST,
                meta: edit.meta,
                definition: d,
            }),
            _ => {}
        }
    }

    // Published Part rev 1 with empty specs.
    project.library.parts.push(Published {
        id: part_id,
        revision: Revision::FIRST,
        meta: DefinitionMeta {
            name: "Espressif Systems ESP32-S3-WROOM-1-N16R8".into(),
            description: String::new(),
            provenance: "preset".into(),
        },
        definition: PartDefinition {
            manufacturer: "Espressif Systems".into(),
            mpn: "ESP32-S3-WROOM-1-N16R8".into(),
            component: ComponentRef::new(comp_id, Revision::FIRST),
            binding: BindingRef::new(bind_id, Revision::FIRST),
            ..PartDefinition::default()
        },
    });

    let mut engine = Engine::from_file(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: Drafts::default(),
    })?;

    // Open a draft of the component (matching part-design workflow), then draft rev 2
    // of the Part reusing lineage `part_id` with a 3.0–3.6 V Supply voltage spec.
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftFrom {
            revision: DefinitionRef {
                kind: DefinitionKind::Component,
                id: comp_id,
                revision: Revision::FIRST,
            },
        }),
    )?;
    let Outcome::DraftCreated { id: drafted_id } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_id,
            manufacturer: "Espressif".into(),
            mpn: "ESP32-S3-WROOM-1-N16R8".into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: Some(Box::new(PartDatasheet {
                title: "esp32-s3-wroom-1.pdf".into(),
                ratings: vec![PrintedRating {
                    field: "Supply voltage".into(),
                    value: "3.0–3.6 V".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::OperatingRange),
                    conditions: Vec::new(),
                    citation: None,
                }],
            })),
        }),
    )?
    else {
        return Err("expected DraftCreated".into());
    };
    assert_eq!(drafted_id, part_id, "must reuse published Part lineage");

    let run_query = |q: &str,
                     include_drafts: bool|
     -> std::result::Result<SearchReport, Box<dyn std::error::Error>> {
        let QueryResult::Search(report) = engine.query(Query::Search {
            query: q.into(),
            limit: None,
            include_drafts,
            filters: Vec::new(),
            natural_language: false,
        })?
        else {
            return Err("expected SearchReport".into());
        };
        Ok(report)
    };

    // With include_drafts: true, typed voltage predicates find the pending draft overlay.
    for q in ["V:3.0V", "V:3.3V", "V:3.6V"] {
        let report = run_query(q, true)?;
        assert_eq!(report.total, 1, "expected 1 hit for `{q}`: {report:?}");
        let entry = &report.results[0].entry;
        assert_eq!(entry.lineage, part_id);
        assert!(entry.draft);
        assert_eq!(entry.revision, Some(Revision::FIRST));
        assert_eq!(entry.fields.len(), 1);
        assert_eq!(entry.fields[0].label, "Supply voltage");
    }
    assert_eq!(run_query("V:5V", true)?.total, 0);

    // Exact MPN search with include_drafts: true returns ONE overlaid Part (no duplicate) with specs.
    let mpn_draft = run_query("mpn:ESP32-S3-WROOM-1-N16R8", true)?;
    assert_eq!(mpn_draft.total, 1);
    assert!(mpn_draft.hidden.is_empty());
    assert_eq!(mpn_draft.results[0].entry.lineage, part_id);
    assert!(mpn_draft.results[0].entry.draft);
    assert_eq!(mpn_draft.results[0].entry.fields.len(), 1);

    // With include_drafts: false, published 39@1 is returned unchanged (empty specs),
    // and V:3.3V finds 0 visible + 1 hidden unpublished draft.
    let v_pub = run_query("V:3.3V", false)?;
    assert_eq!(v_pub.total, 0);
    assert_eq!(
        v_pub.hidden,
        [Hidden {
            reason: "unpublished draft".into(),
            count: 1
        }]
    );

    let mpn_pub = run_query("mpn:ESP32-S3-WROOM-1-N16R8", false)?;
    assert_eq!(mpn_pub.total, 1);
    assert!(
        mpn_pub.hidden.is_empty(),
        "already-visible lineage must not also be counted as hidden"
    );
    assert_eq!(mpn_pub.results[0].entry.lineage, part_id);
    assert_eq!(mpn_pub.results[0].entry.revision, Some(Revision::FIRST));
    assert!(mpn_pub.results[0].entry.draft);
    assert!(mpn_pub.results[0].entry.fields.is_empty());

    // Index::entries() remains deduplicated (no duplicate lineage rows).
    let idx = Index::of_project(engine.project(), engine.drafts())?;
    let part_rows = idx
        .entries()
        .iter()
        .filter(|e| e.lineage == part_id)
        .count();
    assert_eq!(part_rows, 1);
    Ok(())
}

/// Regression for Item 5 (jobs/0432 INA226AIDGSR): `library.draft_part` preserves
/// both a factual non-blank `description` on the Part and the verified datasheet
/// `package_code` (`Package code: ...`) on the open Package draft so catalog
/// search matches `pkg:DGS`, `pkg:VSSOP`, `pkg:VSSOP-10`, `pkg:MSOP`,
/// `pkg:MSOP-10`, vendor drawing codes like `pkg:PW` / `pkg:NDE`, and plain-text
/// description queries (`"current monitor"`), without false-matching `pkg:DGK`
/// or `pkg:SOIC-8`.
#[test]
fn draft_part_description_and_declared_package_code_are_searchable() -> TestResult {
    use crate::library::drafts;
    use crate::{Engine, LibraryCommand, NewBoard, Operation, Outcome};

    let _context = crate::library::standards::Context::fixture()?.enter();
    let mut project = Project::new(&NewBoard::fixture());
    let mut draft_store = Drafts::default();

    let comp_dgs = project.allocate_definition()?;
    let sym_dgs = project.allocate_definition()?;
    let pkg_dgs = project.allocate_definition()?;
    let fp_dgs = project.allocate_definition()?;
    let bind_dgs = project.allocate_definition()?;
    for mut edit in build_multi_pin_definitions(
        comp_dgs,
        sym_dgs,
        pkg_dgs,
        fp_dgs,
        bind_dgs,
        Revision::FIRST,
        "INA226AIDGSR",
        "INA226AIDGSR package",
        10,
        0.5,
        [3.0, 4.9, 0.95],
    )? {
        if edit.id == pkg_dgs {
            edit.meta.description =
                "SO-10 0.5 mm, 3.0 × 3.0 mm body (customised): envelope 3.0 × 4.9 × 0.95 mm."
                    .into();
        }
        drafts::create(
            &mut draft_store,
            &project.library,
            edit.id,
            None,
            edit.meta,
            edit.definition,
        )?;
    }

    let comp_nde = project.allocate_definition()?;
    let sym_nde = project.allocate_definition()?;
    let pkg_nde = project.allocate_definition()?;
    let fp_nde = project.allocate_definition()?;
    let bind_nde = project.allocate_definition()?;
    for mut edit in build_multi_pin_definitions(
        comp_nde,
        sym_nde,
        pkg_nde,
        fp_nde,
        bind_nde,
        Revision::FIRST,
        "LM7805CT/NOPB",
        "LM7805CT package",
        3,
        2.54,
        [10.16, 4.5, 15.0],
    )? {
        if edit.id == pkg_nde {
            edit.meta.description = "3-lead power package, 2.54 mm pitch.".into();
        }
        drafts::create(
            &mut draft_store,
            &project.library,
            edit.id,
            None,
            edit.meta,
            edit.definition,
        )?;
    }

    let comp_pw = project.allocate_definition()?;
    let sym_pw = project.allocate_definition()?;
    let pkg_pw = project.allocate_definition()?;
    let fp_pw = project.allocate_definition()?;
    let bind_pw = project.allocate_definition()?;
    for mut edit in build_multi_pin_definitions(
        comp_pw,
        sym_pw,
        pkg_pw,
        fp_pw,
        bind_pw,
        Revision::FIRST,
        "TCA9548APWR",
        "TCA9548APWR package",
        24,
        0.65,
        [7.8, 6.4, 1.0],
    )? {
        if edit.id == pkg_pw {
            edit.meta.provenance =
                "Made by the generator ‘Gull-wing packages’ from the preset ‘TSSOP-24 4.4 mm’."
                    .into();
            edit.meta.description =
                "SO-24 0.65 mm, 7.8 × 4.4 mm body (customised): envelope 7.8 × 6.4 × 1.0 mm."
                    .into();
        }
        drafts::create(
            &mut draft_store,
            &project.library,
            edit.id,
            None,
            edit.meta,
            edit.definition,
        )?;
    }

    let comp_soic8 = project.allocate_definition()?;
    let sym_soic8 = project.allocate_definition()?;
    let pkg_soic8 = project.allocate_definition()?;
    let fp_soic8 = project.allocate_definition()?;
    let bind_soic8 = project.allocate_definition()?;
    for mut edit in build_multi_pin_definitions(
        comp_soic8,
        sym_soic8,
        pkg_soic8,
        fp_soic8,
        bind_soic8,
        Revision::FIRST,
        "TL072CDR",
        "TL072CDR package",
        8,
        1.27,
        [4.9, 5.995, 1.63],
    )? {
        if edit.id == pkg_soic8 {
            edit.meta.provenance =
                "Made by the generator ‘Gull-wing packages’ from the preset ‘SOIC-8 3.9 mm’."
                    .into();
            edit.meta.description =
                "SO-8 1.27 mm, 4.9 × 3.9 mm body (customised): envelope 4.9 × 5.995 × 1.63 mm."
                    .into();
        }
        drafts::create(
            &mut draft_store,
            &project.library,
            edit.id,
            None,
            edit.meta,
            edit.definition,
        )?;
    }

    let mut engine = Engine::from_file(EditorFile {
        version: FILE_VERSION,
        project,
        drafts: draft_store,
    })?;

    let Outcome::DraftCreated { id: part_dgs } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_dgs,
            manufacturer: "Texas Instruments".into(),
            mpn: "INA226AIDGSR".into(),
            binding: None,
            description: Some(
                "36-V, 16-bit, ultra-precise I2C output current/voltage/power monitor with alert"
                    .into(),
            ),
            package_code: Some("VSSOP (DGS)".into()),
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for INA226AIDGSR".into());
    };

    // Re-drafting without `description` preserves the existing description, and
    // repeating the same `package_code` does not duplicate the Package code line.
    let Outcome::DraftCreated { id: reused_dgs } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_dgs,
            manufacturer: "Texas Instruments".into(),
            mpn: "INA226AIDGSR".into(),
            binding: None,
            description: None,
            package_code: Some("VSSOP (DGS)".into()),
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated on reuse".into());
    };
    assert_eq!(reused_dgs, part_dgs);
    let pkg_desc = &engine
        .drafts()
        .get(pkg_dgs)
        .ok_or("missing pkg draft")?
        .meta
        .description;
    assert!(pkg_desc.contains("SO-10 0.5 mm"), "{pkg_desc}");
    assert_eq!(
        pkg_desc.matches("Package code: VSSOP (DGS)").count(),
        1,
        "must not duplicate Package code line: {pkg_desc}"
    );

    let Outcome::DraftCreated { id: part_nde } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_nde,
            manufacturer: "Texas Instruments".into(),
            mpn: "LM7805CT/NOPB".into(),
            binding: None,
            description: Some("1.5-A 5-V fixed positive linear voltage regulator".into()),
            package_code: Some("TO-220 (NDE)".into()),
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for LM7805CT/NOPB".into());
    };

    let idx = Index::of_project(engine.project(), engine.drafts())?;
    for query in [
        "kind:part pkg:DGS",
        "kind:part pkg:VSSOP",
        "kind:part pkg:VSSOP-10",
        "kind:part pkg:MSOP",
        "kind:part pkg:MSOP-10",
        "kind:part current monitor",
    ] {
        let hit = search_with_drafts(&idx, query, true)?;
        assert!(
            hit.results.iter().any(|h| h.entry.lineage == part_dgs),
            "expected INA226AIDGSR to match `{query}`: {hit:?}"
        );
    }
    for unwanted in [
        "kind:part pkg:DGK",
        "kind:part pkg:SOIC-8",
        "kind:part pkg:SOIC-10",
        "kind:part pkg:SO-10",
        "kind:part pkg:SOP-10",
        "kind:part pkg:SOIC",
        "kind:part pkg:SOP",
        "kind:part pkg:NDE",
    ] {
        let hit = search_with_drafts(&idx, unwanted, true)?;
        assert!(
            !hit.results.iter().any(|h| h.entry.lineage == part_dgs),
            "expected INA226AIDGSR NOT to match `{unwanted}`: {hit:?}"
        );
    }
    let Outcome::DraftCreated { id: part_pw } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_pw,
            manufacturer: "Texas Instruments".into(),
            mpn: "TCA9548APWR".into(),
            binding: None,
            description: Some("8-channel I2C switch".into()),
            package_code: Some("PW".into()),
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for TCA9548APWR".into());
    };
    let Outcome::DraftCreated { id: part_soic8 } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component: comp_soic8,
            manufacturer: "Texas Instruments".into(),
            mpn: "TL072CDR".into(),
            binding: None,
            description: Some("Dual low-noise JFET op-amp".into()),
            package_code: Some("D".into()),
            datasheet: None,
        }),
    )?
    else {
        return Err("expected DraftCreated for TL072CDR".into());
    };
    let idx = Index::of_project(engine.project(), engine.drafts())?;
    for query in [
        "kind:part pkg:TSSOP-24",
        "kind:part pkg:TSSOP",
        "kind:part pkg:PW",
    ] {
        let hit = search_with_drafts(&idx, query, true)?;
        assert!(
            hit.results.iter().any(|h| h.entry.lineage == part_pw),
            "expected TCA9548APWR to match `{query}`: {hit:?}"
        );
    }
    for unwanted in [
        "kind:part pkg:SOIC-24",
        "kind:part pkg:SO-24",
        "kind:part pkg:SOP-24",
        "kind:part pkg:SOIC",
        "kind:part pkg:SOP",
    ] {
        let hit = search_with_drafts(&idx, unwanted, true)?;
        assert!(
            !hit.results.iter().any(|h| h.entry.lineage == part_pw),
            "expected TCA9548APWR NOT to match `{unwanted}`: {hit:?}"
        );
    }
    for query in [
        "kind:part pkg:SOIC-8",
        "kind:part pkg:SO-8",
        "kind:part pkg:SOP-8",
        "kind:part pkg:SOIC",
        "kind:part pkg:SOP",
    ] {
        let hit = search_with_drafts(&idx, query, true)?;
        assert!(
            hit.results.iter().any(|h| h.entry.lineage == part_soic8),
            "expected true SOIC-8 TL072CDR to match `{query}`: {hit:?}"
        );
    }
    for query in [
        "kind:part pkg:NDE",
        "kind:part pkg:TO-220",
        "kind:part linear regulator",
    ] {
        let hit = search_with_drafts(&idx, query, true)?;
        assert!(
            hit.results.iter().any(|h| h.entry.lineage == part_nde),
            "expected LM7805CT/NOPB to match `{query}`: {hit:?}"
        );
    }
    Ok(())
}
