//! Integration tests for ODB++ v8.1 deterministic archive generation, 100%
//! read-back parity on `examples/esp32-s31-devboard` and a `2×3` Step-and-Repeat
//! panel, and `fab.panel_suggest` on an overhanging USB-C board edge.
use sparksmith_core::fabrication::panel::{self, ResolvedPanel};
use sparksmith_core::fabrication::panel_suggest::{DepanelPreference, PanelSuggestRequest};
use sparksmith_core::fabrication::{
    self, FabricationCommand, FabricationOptions, Outputs, ProductionSnapshot, readback,
};
use sparksmith_core::model::panel::{DepanelMethod, PanelEdge, PanelLayout};
use sparksmith_core::{Engine, Operation, Query, QueryResult};
use sparksmith_io::odb_archive;
use std::path::Path;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn load_esp32_file() -> Fallible<sparksmith_core::format::EditorFile> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    Ok(sparksmith_io::read_project(&path)?)
}

#[test]
fn esp32_odb_100_percent_readback_parity_and_sha256_determinism() -> Fallible {
    let project = load_esp32_file()?.project;
    let snapshot = ProductionSnapshot::resolve(&project, None)?;
    let base_opts = FabricationOptions {
        base_name: Some("esp32-s31-devboard".into()),
        creation_date: None,
        outputs: Outputs {
            odb: false,
            ..Outputs::default()
        },
        ..FabricationOptions::default()
    };
    let opts = FabricationOptions {
        outputs: Outputs {
            odb: true,
            ..base_opts.outputs
        },
        ..base_opts.clone()
    };

    // Public ODB++ export is refused cleanly in v0.3.5.
    let err = fabrication::generate(&snapshot, &opts, &Default::default())
        .err()
        .ok_or("expected ODB++ refusal in v0.3.5")?;
    assert!(
        err.to_string().contains("ODB++") && err.to_string().contains("temporarily disabled"),
        "unexpected error: {err}"
    );

    let set1 = fabrication::generate(&snapshot, &base_opts, &Default::default())?;
    assert!(set1.files.len() <= fabrication::MAX_FILES);

    // Internal ODB++ emitter determinism & readback parity remain verified directly.
    let odb1 = fabrication::odb::archive_file(
        snapshot.project(),
        &set1.identity,
        &opts,
        "esp32-s31-devboard",
    )?;
    let odb2 = fabrication::odb::archive_file(
        snapshot.project(),
        &set1.identity,
        &opts,
        "esp32-s31-devboard",
    )?;
    assert_eq!(odb1.name, "esp32-s31-devboard-odb.tgz");
    assert_eq!(
        odb_archive::sha256_hex(&odb1.bytes),
        odb_archive::sha256_hex(&odb2.bytes),
        "consecutive ODB++ runs must produce byte-identical archives"
    );
    assert_eq!(odb1.bytes, odb2.bytes);

    // Full readback parity across every Gerber, Excellon, CSV, Job AND ODB++ layer!
    let mut pairs: Vec<(String, Vec<u8>)> = set1
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    pairs.push((odb1.name.clone(), odb1.bytes.clone()));
    let mismatches = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &set1.identity,
            drawing: None,
        },
        &pairs,
        &mut |_| true,
    )?;
    assert!(
        mismatches.is_empty(),
        "esp32-s31-devboard ODB++ readback parity mismatches: {mismatches:?}"
    );

    // Fault-injection: dropping a net from ODB++ must fail readback parity!
    let mut tree = sparksmith_core::fabrication::odb::unpack_tgz(&odb1.bytes)?;
    let eda_key = "esp32-s31-devboard/steps/pcb/eda/data";
    let orig_eda = String::from_utf8(
        tree.get(eda_key)
            .ok_or("missing eda/data in unpacked tree")?
            .clone(),
    )?;
    let broken_eda: String = orig_eda
        .lines()
        .filter(|l| !l.starts_with("NET "))
        .map(|l| format!("{l}\n"))
        .collect();
    tree.insert(eda_key.into(), broken_eda.into_bytes());
    let bad_tgz = sparksmith_core::fabrication::odb::pack_tgz(&tree)?;
    let mut bad_pairs = pairs;
    for (name, bytes) in &mut bad_pairs {
        if name == "esp32-s31-devboard-odb.tgz" {
            *bytes = bad_tgz.clone();
        }
    }
    let bad_found = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &set1.identity,
            drawing: None,
        },
        &bad_pairs,
        &mut |_| true,
    )?;
    assert!(
        !bad_found.is_empty(),
        "readback must detect missing EDA nets in ODB++ archive"
    );
    Ok(())
}

#[test]
fn esp32_panel_suggest_forbids_vscore_on_overhanging_usbc_edge_and_2x3_step_repeat_parity()
-> Fallible {
    let mut file = load_esp32_file()?;
    // Ensure USB-C connector J1 actively overhangs a board edge (or verify
    // existing overhang; push J1 slightly past the edge if flush so the test
    // explicitly exercises an overhanging USB-C receptacle).
    let unit_bounds = file.project.board().bounds();
    let existing = panel::unit_overhangs(&file.project);
    let has_usbc_overhang = existing.iter().any(|ov| ov.designator == "J1");
    if !has_usbc_overhang
        && let Some(j1) = file.project.instance_by_designator("J1").map(|i| i.id)
        && let Some(place) = file
            .project
            .placements
            .iter_mut()
            .find(|p| p.instance == j1)
    {
        // Place J1 so its connector body extends past the south (-Y) board edge.
        place.position.y_nm = sparksmith_core::units::Nm::from_mm_f64_rounded(unit_bounds.min[1])?;
    }

    let overhangs = panel::unit_overhangs(&file.project);
    let j1_ov = overhangs
        .iter()
        .find(|ov| ov.designator == "J1")
        .ok_or("expected J1 USB-C overhang to be detected")?;
    let overhanging_edges = j1_ov.edges();
    assert!(
        !overhanging_edges.is_empty(),
        "J1 must overhang at least one board edge"
    );

    let mut engine = Engine::from_file(file)?;
    let QueryResult::PanelSuggestion(suggestion) =
        engine.query(Query::PanelSuggest(PanelSuggestRequest {
            cols: Some(2),
            rows: Some(3),
            prefer_method: DepanelPreference::Auto,
            ..PanelSuggestRequest::default()
        }))?
    else {
        return Err("expected PanelSuggestion".into());
    };

    // 1. Must forbid V-score on every overhanging USB-C edge!
    for &edge in &overhanging_edges {
        let hazard = suggestion
            .edge_hazards
            .iter()
            .find(|h| h.edge == edge)
            .ok_or("missing edge hazard")?;
        assert!(
            hazard.vscore_forbidden,
            "V-score must be forbidden on overhanging edge {:?}",
            edge
        );
        assert!(
            hazard.overhanging_parts.iter().any(|p| p == "J1"),
            "hazard must name overhanging connector J1"
        );
    }
    assert!(
        !matches!(suggestion.spec.depanel, DepanelMethod::VScore),
        "must not choose pure V-score when USB-C overhangs an edge"
    );

    // A chosen style is made as chosen or refused, never swapped (live QA
    // BUG-S4-09): V-score is refused naming J1, mouse-bite is mouse-bite.
    let chosen = |prefer_method| {
        engine.query(Query::PanelSuggest(PanelSuggestRequest {
            cols: Some(2),
            rows: Some(3),
            prefer_method,
            ..PanelSuggestRequest::default()
        }))
    };
    match chosen(DepanelPreference::VScore) {
        Err(sparksmith_core::Error::Invalid(text)) => {
            assert!(text.contains("V-score") && text.contains("J1"), "{text}");
        }
        other => return Err(format!("V-score across J1 must be refused: {other:?}").into()),
    }
    let QueryResult::PanelSuggestion(tabs) = chosen(DepanelPreference::MouseBite)? else {
        return Err("expected PanelSuggestion".into());
    };
    assert!(matches!(tabs.spec.depanel, DepanelMethod::MouseBite { .. }));

    // 2. Must pass 100% of `fabcheck::panel` rules!
    assert!(
        suggestion.check_findings.is_empty(),
        "suggested panel must pass all fabcheck panel rules: {:?}",
        suggestion.check_findings
    );
    let check_report = panel::check(engine.project(), &suggestion.spec)?;
    assert!(
        check_report.passed(),
        "fabcheck::panel failed: {:?}",
        check_report.findings
    );

    // 3. Apply via `fab.panel_set` and verify 2×3 Step-and-Repeat ODB++ parity!
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Fabrication(FabricationCommand::PanelSet {
            panel: suggestion.spec.clone(),
        }),
    )?;
    let resolved = ResolvedPanel::resolve(engine.project(), &suggestion.spec)?;
    assert_eq!(resolved.slots.len(), 6, "2x3 panel must have 6 unit slots");

    // Verify no V-score line crosses any overhanging edge!
    for ov in &resolved.panel_overhangs {
        for vs in &resolved.vscores {
            assert!(
                ov.overhang_box.distance_to_segment(vs.from, vs.to) >= 0.05,
                "V-score line must never cross overhanging part {}",
                ov.designator
            );
        }
    }

    let snapshot = ProductionSnapshot::resolve(engine.project(), None)?;
    let base_opts = FabricationOptions {
        base_name: Some("esp32-panel-2x3".into()),
        creation_date: None,
        outputs: Outputs {
            odb: false,
            ..Outputs::default()
        },
        ..FabricationOptions::default()
    };
    let opts = FabricationOptions {
        outputs: Outputs {
            odb: true,
            ..base_opts.outputs
        },
        ..base_opts.clone()
    };
    assert!(fabrication::generate(&snapshot, &opts, engine.check_settings()).is_err());

    let set = fabrication::generate(&snapshot, &base_opts, engine.check_settings())?;
    let odb_file = fabrication::odb::archive_file(
        snapshot.project(),
        &set.identity,
        &opts,
        "esp32-panel-2x3",
    )?;

    // Check ODB++ Step-and-Repeat structure and full readback parity!
    let mut pairs: Vec<(String, Vec<u8>)> = set
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    pairs.push((odb_file.name.clone(), odb_file.bytes.clone()));
    let mismatches = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &set.identity,
            drawing: None,
        },
        &pairs,
        &mut |_| true,
    )?;
    assert!(
        mismatches.is_empty(),
        "2x3 Step-and-Repeat panel ODB++ readback mismatches: {mismatches:?}"
    );
    assert!(!odb_file.bytes.is_empty());

    // Confirm PanelLayout::Grid dimensions are 2×3.
    match suggestion.spec.layout {
        PanelLayout::Grid { cols, rows, .. } => assert_eq!((cols, rows), (2, 3)),
        _ => return Err("expected Grid layout".into()),
    }
    let _ = PanelEdge::North;
    Ok(())
}
