//! Mixed-board smart panelization tests: backwards-compatible serde of legacy
//! single-board `PanelSpec`, heterogeneous `PanelSpec` with `boards` +
//! `board_id`/`array`, shelf/bin-packing with overhang-aware V-score vs
//! routed slots + mouse-bite selection, merged Gerber/Excellon output, native
//! multi-step ODB++ `STEP-REPEAT`, and unified panel CPL/BOM.
use super::Fallible;
use crate::Engine;
use crate::fabrication::mixed_panel::{
    self, MixedBoardInput, MixedPanelSuggestRequest, ResolvedMixedPanel,
};
use crate::fabrication::panel_suggest::DepanelPreference;
use crate::fabrication::{FabricationOptions, FileGroup, Outputs};
use crate::model::Project;
use crate::model::panel::{
    DepanelMethod, PanelBoardRef, PanelLayout, PanelSlot, PanelSpec, PerimeterRails, SlotArray,
};
use crate::units::{Nm, PointNm};
use sparksmith_fabcheck::odb;
use std::collections::BTreeMap;

/// Build a clean demo project resized to `(width_mm, height_mm)`, keeping all
/// placed parts centered cleanly inside the board outline (plus optional
/// east-edge overhang to simulate an edge-mounted USB-C / header connector).
fn make_board(width_mm: f64, height_mm: f64, overhang_east: bool) -> Fallible<Project> {
    let engine = Engine::demo()?;
    let mut proj = engine.project().clone();
    proj.board_size = PointNm::from_mm_f64_rounded([width_mm, height_mm])?;
    // Move existing placements neatly inside the board (or onto east edge if overhanging).
    for (idx, p) in proj.placements.iter_mut().enumerate() {
        let pos = if overhang_east && idx == 0 {
            [width_mm, height_mm * 0.5]
        } else {
            [width_mm * 0.35 + (idx as f64) * 6.0, height_mm * 0.5]
        };
        p.position = PointNm::from_mm_f64_rounded(pos)?;
    }
    // Keep tracks within the board too.
    for t in &mut proj.tracks {
        t.start = PointNm::from_mm_f64_rounded([width_mm * 0.35, height_mm * 0.5])?;
        t.end = PointNm::from_mm_f64_rounded([width_mm * 0.35 + 6.0, height_mm * 0.5])?;
    }
    proj.vias.clear();
    proj.fills.clear();
    Ok(proj)
}

#[test]
fn legacy_single_board_panel_spec_serde_backwards_compatible() -> Fallible<()> {
    // Legacy single-board Grid JSON (no `boards` field).
    let legacy_grid = r#"{
        "layout": {
            "kind": "grid",
            "cols": 2,
            "rows": 3,
            "pitch_x_nm": 50000000,
            "pitch_y_nm": 40000000
        },
        "depanel": { "kind": "v_score" },
        "rails": { "top_nm": 5000000, "bottom_nm": 5000000, "left_nm": 0, "right_nm": 0 }
    }"#;
    let parsed: PanelSpec = serde_json::from_str(legacy_grid)?;
    parsed.validate()?;
    assert!(!parsed.is_mixed_boards());
    assert_eq!(parsed.unit_count(), 6);
    // Serializing back must omit empty `boards`.
    let out = serde_json::to_string(&parsed)?;
    assert!(
        !out.contains("\"boards\""),
        "empty boards must be skipped: {out}"
    );

    // Legacy single-board Mixed JSON (no `board_id`, no `array`).
    let legacy_mixed = r#"{
        "layout": {
            "kind": "mixed",
            "slots": [
                { "origin": {"x_nm": 0, "y_nm": 0}, "rotation_mdeg": 0, "label": "A1" },
                { "origin": {"x_nm": 60000000, "y_nm": 0}, "rotation_mdeg": 90000 }
            ]
        },
        "depanel": { "kind": "hybrid" }
    }"#;
    let parsed_mixed: PanelSpec = serde_json::from_str(legacy_mixed)?;
    parsed_mixed.validate()?;
    assert!(!parsed_mixed.is_mixed_boards());
    assert_eq!(parsed_mixed.unit_count(), 2);
    let out_mixed = serde_json::to_string(&parsed_mixed)?;
    assert!(!out_mixed.contains("\"board_id\""));
    assert!(!out_mixed.contains("\"array\""));
    Ok(())
}

#[test]
fn heterogeneous_panel_spec_serde_and_array_validation() -> Fallible<()> {
    let spec = PanelSpec {
        layout: PanelLayout::Mixed {
            slots: vec![
                PanelSlot {
                    board_id: Some("main".into()),
                    origin: PointNm::new(Nm::new(0)?, Nm::new(5_000_000)?),
                    rotation_mdeg: crate::units::Angle::ZERO,
                    array: None,
                    label: Some("B1".into()),
                },
                PanelSlot {
                    board_id: Some("ui".into()),
                    origin: PointNm::new(Nm::new(62_000_000)?, Nm::new(5_000_000)?),
                    rotation_mdeg: crate::units::Angle::ZERO,
                    array: Some(SlotArray {
                        cols: 1,
                        rows: 2,
                        pitch_x_nm: Nm::new(30_000_000)?,
                        pitch_y_nm: Nm::new(22_000_000)?,
                    }),
                    label: Some("B2".into()),
                },
            ],
        },
        depanel: DepanelMethod::Hybrid,
        rails: PerimeterRails::top_bottom(Nm::new(5_000_000)?),
        tooling_holes: Vec::new(),
        fiducials: Vec::new(),
        hybrid_mouse_bite: None,
        hybrid_vscore_horizontal: None,
        hybrid_vscore_vertical: None,
        boards: vec![
            PanelBoardRef {
                id: "main".into(),
                project_path: Some("main.sparksmith".into()),
                title: Some("Mainboard".into()),
                prefix: Some("B1".into()),
                width_nm: Nm::new(60_000_000)?,
                height_nm: Nm::new(40_000_000)?,
                count: 1,
            },
            PanelBoardRef {
                id: "ui".into(),
                project_path: Some("ui.sparksmith".into()),
                title: Some("UI Board".into()),
                prefix: Some("B2".into()),
                width_nm: Nm::new(28_000_000)?,
                height_nm: Nm::new(20_000_000)?,
                count: 2,
            },
        ],
        rationale: None,
    };

    spec.validate()?;
    assert!(spec.is_mixed_boards());
    assert_eq!(spec.unit_count(), 3);
    let json = serde_json::to_string_pretty(&spec)?;
    let roundtrip: PanelSpec = serde_json::from_str(&json)?;
    assert_eq!(roundtrip, spec);

    // Unknown board_id must fail validation.
    let mut bad = spec.clone();
    if let PanelLayout::Mixed { ref mut slots } = bad.layout {
        slots[0].board_id = Some("nonexistent".into());
    }
    assert!(bad.validate().is_err());
    Ok(())
}

#[test]
fn mixed_board_shelf_packing_chooses_vscore_on_clean_seams_and_mouse_bite_on_overhang()
-> Fallible<()> {
    // 3 distinct boards:
    // - mainboard: 60x40 mm (clean rectangular edges)
    // - daughterboard: 40x40 mm (same height as mainboard, WITH overhanging connector on east!)
    // - ui: 35x25 mm (different height -> staggered shelf!)
    let main = make_board(60.0, 40.0, false)?;
    let daughter = make_board(40.0, 40.0, true)?;
    let ui = make_board(35.0, 25.0, false)?;

    // Confirm daughterboard has an active overhanging component.
    let db_ovs = crate::fabrication::panel::unit_overhangs(&daughter);
    assert!(
        !db_ovs.is_empty(),
        "daughterboard fixture must have an overhanging component"
    );

    let inputs = [
        MixedBoardInput {
            id: "mainboard",
            prefix: "B1",
            title: Some("Mainboard"),
            project_path: Some("mainboard.sparksmith"),
            project: &main,
            count: 1,
        },
        MixedBoardInput {
            id: "daughterboard",
            prefix: "B2",
            title: Some("Daughterboard"),
            project_path: Some("daughterboard.sparksmith"),
            project: &daughter,
            count: 1,
        },
        MixedBoardInput {
            id: "ui",
            prefix: "B3",
            title: Some("UI Board"),
            project_path: Some("ui.sparksmith"),
            project: &ui,
            count: 2,
        },
    ];

    let req = MixedPanelSuggestRequest {
        max_panel_x_nm: Some(Nm::new(180_000_000)?),
        max_panel_y_nm: Some(Nm::new(150_000_000)?),
        rail_width_nm: Some(Nm::new(5_000_000)?),
        prefer_method: DepanelPreference::Auto,
        allow_rotation_90: false,
        ..MixedPanelSuggestRequest::default()
    };

    let suggestion = mixed_panel::suggest_mixed(&inputs, &req)?;
    assert_eq!(suggestion.distinct_boards, 3);
    assert_eq!(suggestion.unit_count, 4);
    assert!(
        suggestion.check_findings.is_empty(),
        "mixed panel must pass all fabcheck rules: {:?}",
        suggestion.check_findings
    );
    assert_eq!(suggestion.spec.tooling_holes.len(), 4);
    assert_eq!(suggestion.spec.fiducials.len(), 3);
    // Must emit V-score on continuous clean horizontal shelf seams AND routed
    // slots + mouse-bites around staggered / overhanging edges!
    assert!(
        !suggestion.resolved.vscores.is_empty(),
        "expected continuous full-panel V-score seams on clean shelf boundaries"
    );
    assert!(
        !suggestion.resolved.routed_slots.is_empty(),
        "expected routed separation channels around staggered / overhanging edges"
    );
    assert!(
        !suggestion.resolved.mouse_bite_holes.is_empty(),
        "expected mouse-bite breakaway perforations on routed edges"
    );

    // Verify no V-score ever clips an overhang or cuts through a board interior.
    let mut map = BTreeMap::new();
    map.insert("mainboard".to_owned(), &main);
    map.insert("daughterboard".to_owned(), &daughter);
    map.insert("ui".to_owned(), &ui);
    let report = mixed_panel::check_mixed_resolved(
        &map,
        &suggestion.spec,
        &suggestion.resolved,
        400_000,
        2_000_000,
    );
    assert!(
        report.passed(),
        "fabcheck panel report failed: {:?}",
        report.findings
    );
    Ok(())
}

#[test]
fn mixed_board_gerber_multi_step_odb_and_unified_cpl_bom() -> Fallible<()> {
    let main = make_board(50.0, 35.0, false)?;
    let sensor = make_board(30.0, 25.0, true)?;
    let ui = make_board(30.0, 20.0, false)?;

    let inputs = [
        MixedBoardInput {
            id: "main",
            prefix: "B1",
            title: Some("Mainboard"),
            project_path: None,
            project: &main,
            count: 1,
        },
        MixedBoardInput {
            id: "sensor",
            prefix: "B2",
            title: Some("Sensor"),
            project_path: None,
            project: &sensor,
            count: 1,
        },
        MixedBoardInput {
            id: "ui",
            prefix: "B3",
            title: Some("UI"),
            project_path: None,
            project: &ui,
            count: 2,
        },
    ];

    let suggestion = mixed_panel::suggest_mixed(&inputs, &MixedPanelSuggestRequest::default())?;
    let mut map = BTreeMap::new();
    map.insert("main".to_owned(), &main);
    map.insert("sensor".to_owned(), &sensor);
    map.insert("ui".to_owned(), &ui);

    // Re-resolve from persisted PanelSpec to confirm full round-trip fidelity!
    let resolved = ResolvedMixedPanel::resolve(&map, &suggestion.spec, 400_000, 2_000_000)?;
    assert_eq!(resolved.slots.len(), 4);

    let opts = FabricationOptions {
        outputs: Outputs {
            odb: true,
            ..Outputs::default()
        },
        ..FabricationOptions::default()
    };
    let files = mixed_panel::generate_mixed_panel(&map, &resolved, &opts, "combo")?;

    // 1. Gerber X2 merged layers + profile + vscore/rout
    assert!(files.iter().any(|f| f.name == "combo-profile.gbr"));
    assert!(
        files
            .iter()
            .any(|f| f.name.ends_with("-l1-top.gbr") || f.name.contains("copper"))
    );
    assert!(
        files
            .iter()
            .any(|f| f.name == "combo-vscore.gbr" || f.name == "combo-rout.gbr")
    );
    // 2. Unified Excellon drills
    assert!(files.iter().any(|f| f.name == "combo-non-plated.drl"));
    // 3. Unified panel CPL with disambiguated board-prefixed designators (`B1:...`, `B2:...`, `B3_1:...`, `B3_2:...`)
    let pos_top = files
        .iter()
        .find(|f| f.name == "combo-pos-top.csv")
        .ok_or("missing combo-pos-top.csv")?;
    let pos_text = std::str::from_utf8(&pos_top.bytes)?;
    assert!(
        pos_text.contains("B1:R1"),
        "missing B1:R1 in CPL:\n{pos_text}"
    );
    assert!(
        pos_text.contains("B2:R1"),
        "missing B2:R1 in CPL:\n{pos_text}"
    );
    assert!(
        pos_text.contains("B3_1:R1"),
        "missing B3_1:R1 in CPL:\n{pos_text}"
    );
    assert!(
        pos_text.contains("B3_2:R1"),
        "missing B3_2:R1 in CPL:\n{pos_text}"
    );

    // 4. Unified panel BOM rolling up across all boards
    let bom = files
        .iter()
        .find(|f| f.name == "combo-bom.csv")
        .ok_or("missing combo-bom.csv")?;
    let bom_text = std::str::from_utf8(&bom.bytes)?;
    assert!(
        bom_text.contains("B1:R1"),
        "missing B1:R1 in BOM:\n{bom_text}"
    );
    assert!(
        bom_text.contains("B2:R1"),
        "missing B2:R1 in BOM:\n{bom_text}"
    );

    // 5. Native multi-step ODB++ v8.1 archive with distinct board steps + panel STEP-REPEAT!
    let odb_file = files
        .iter()
        .find(|f| f.group == FileGroup::Odb)
        .ok_or("missing combo-odb.tgz")?;
    let archive = odb::parse_tgz(&odb_file.bytes)?;
    assert_eq!(archive.info.version_major, 8);
    assert_eq!(archive.info.version_minor, 1);
    assert!(
        archive.steps.contains_key("pcb_main"),
        "steps: {:?}",
        archive.steps.keys()
    );
    assert!(archive.steps.contains_key("pcb_sensor"));
    assert!(archive.steps.contains_key("pcb_ui"));
    let panel_step = archive.steps.get("panel").ok_or("missing panel step")?;
    assert_eq!(panel_step.header.step_repeats.len(), 4);
    let sr_names: Vec<&str> = panel_step
        .header
        .step_repeats
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert!(sr_names.contains(&"pcb_main"));
    assert!(sr_names.contains(&"pcb_sensor"));
    assert_eq!(sr_names.iter().filter(|&&n| n == "pcb_ui").count(), 2);
    Ok(())
}
