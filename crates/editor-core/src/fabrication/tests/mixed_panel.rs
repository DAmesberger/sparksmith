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
use crate::fabrication::{FabricationOptions, Outputs};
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
fn single_board_grid_retains_functionality_and_mixed_slots_require_explicit_board_id()
-> Fallible<()> {
    // Single-board Grid JSON (no `boards` field) remains valid.
    let single_grid = r#"{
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
    let parsed: PanelSpec = serde_json::from_str(single_grid)?;
    parsed.validate()?;
    assert!(!parsed.is_mixed_boards());
    assert_eq!(parsed.unit_count(), 6);
    // Serializing back omits empty `boards`.
    let out = serde_json::to_string(&parsed)?;
    assert!(
        !out.contains("\"boards\""),
        "empty boards must be skipped: {out}"
    );

    // Mixed layout slots WITHOUT explicit `board_id` MUST be refused (no silent primary inference).
    let missing_board_id_mixed = r#"{
        "layout": {
            "kind": "mixed",
            "slots": [
                { "origin": {"x_nm": 0, "y_nm": 0}, "rotation_mdeg": 0, "label": "A1" },
                { "origin": {"x_nm": 60000000, "y_nm": 0}, "rotation_mdeg": 90000 }
            ]
        },
        "depanel": { "kind": "hybrid" }
    }"#;
    let parsed_missing: PanelSpec = serde_json::from_str(missing_board_id_mixed)?;
    assert!(
        parsed_missing.validate().is_err(),
        "mixed panel slots without explicit board_id must be rejected"
    );

    // Single-board Mixed layout WITH explicit `board_id` on every slot stays valid!
    let explicit_mixed = r#"{
        "layout": {
            "kind": "mixed",
            "slots": [
                { "board_id": "main", "origin": {"x_nm": 0, "y_nm": 0}, "rotation_mdeg": 0, "label": "A1" },
                { "board_id": "main", "origin": {"x_nm": 60000000, "y_nm": 0}, "rotation_mdeg": 90000 }
            ]
        },
        "depanel": { "kind": "hybrid" }
    }"#;
    let parsed_explicit: PanelSpec = serde_json::from_str(explicit_mixed)?;
    parsed_explicit.validate()?;
    assert!(!parsed_explicit.is_mixed_boards());
    assert_eq!(parsed_explicit.unit_count(), 2);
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
            odb: false,
            ..crate::fabrication::ReleaseCapabilities::for_kind(
                crate::fabrication::ReleaseKind::MixedPanel,
            )
            .default_outputs()
        },
        ..FabricationOptions::default()
    };
    let files = mixed_panel::generate_mixed_panel(&map, &resolved, &opts, "combo")?;

    // Public ODB++ export on mixed panel is refused cleanly in v0.3.5.
    let odb_opts = FabricationOptions {
        outputs: Outputs {
            odb: true,
            ..opts.outputs
        },
        ..opts.clone()
    };
    assert!(mixed_panel::generate_mixed_panel(&map, &resolved, &odb_opts, "combo").is_err());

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

    // 5. Internal multi-step ODB++ v8.1 emitter still constructs distinct board steps + panel STEP-REPEAT.
    let stackup = mixed_panel::resolve_mixed_panel_stackup(
        &map,
        resolved.slots.iter().map(|s| s.board_id.as_str()),
    )?;
    let identity = crate::fabrication::Identity {
        name: "combo".into(),
        ..crate::fabrication::Identity::default()
    };
    let odb_file = crate::fabrication::odb::mixed_panel_archive_file(
        &stackup, &map, &resolved, &identity, &odb_opts, "combo",
    )?;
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

/// Build an independent 4-layer board containing through (L1-L4), L1-L2 blind,
/// and L2-L3 buried vias with asymmetric tenting.
fn make_four_layer_hdi_board(width_mm: f64, height_mm: f64) -> Fallible<Project> {
    use crate::model::{CopperLayer, Stackup, Via, ViaFill, ViaSpan, ViaTenting};

    let mut proj = make_board(width_mm, height_mm, false)?;
    proj.stackup = Stackup::preset(4)?;
    let net = proj.nets.first().ok_or("missing net")?.id;
    let mut next_id = proj.next_id;
    let mut add_via =
        |at: [f64; 2], drill: f64, dia: f64, span: ViaSpan, tenting: ViaTenting| -> Fallible<()> {
            let id = next_id;
            next_id += 1;
            proj.vias.push(Via {
                id,
                net,
                position: PointNm::from_mm_f64_rounded(at)?,
                drill_nm: Nm::from_mm_f64_rounded(drill)?,
                diameter_nm: Nm::from_mm_f64_rounded(dia)?,
                span,
                tenting,
                fill: ViaFill::None,
                backdrill: None,
                locked: false,
            });
            Ok(())
        };
    add_via([8.0, 6.0], 0.300, 0.600, ViaSpan::Through, ViaTenting::Top)?;
    add_via(
        [12.0, 6.0],
        0.200,
        0.450,
        ViaSpan::Blind {
            start_layer: CopperLayer::Top,
            end_layer: CopperLayer::Inner(1),
        },
        ViaTenting::None,
    )?;
    add_via(
        [16.0, 6.0],
        0.250,
        0.500,
        ViaSpan::Buried {
            start_layer: CopperLayer::Inner(1),
            end_layer: CopperLayer::Inner(2),
        },
        ViaTenting::None,
    )?;
    proj.next_id = next_id;
    Ok(proj)
}

#[test]
fn panel_and_mixed_panel_excellon_preserve_via_spans_and_readback_rejects_collapsed_drills()
-> Fallible<()> {
    use crate::fabrication::{self, ProductionSnapshot, readback};
    use crate::model::Stackup;
    use sparksmith_fabcheck::excellon;

    // 1. Single-board 2x1 panel with 4-layer through + L1-L2 blind + L2-L3 buried vias.
    let mut panel_proj = make_four_layer_hdi_board(40.0, 30.0)?;
    panel_proj.production.panel = Some(PanelSpec {
        layout: PanelLayout::Grid {
            cols: 2,
            rows: 1,
            pitch_x_nm: Nm::new(40_000_000)?,
            pitch_y_nm: Nm::new(30_000_000)?,
            alternate_rows_180: false,
            alternate_cols_180: false,
        },
        depanel: DepanelMethod::VScore,
        rails: PerimeterRails::top_bottom(Nm::new(5_000_000)?),
        tooling_holes: Vec::new(),
        fiducials: Vec::new(),
        hybrid_mouse_bite: None,
        hybrid_vscore_horizontal: None,
        hybrid_vscore_vertical: None,
        boards: Vec::new(),
        rationale: None,
    });
    let snapshot = ProductionSnapshot::resolve(&panel_proj, None)?;
    let opts = FabricationOptions {
        base_name: Some("hdi_panel".into()),
        outputs: Outputs {
            gerber: true,
            drill: true,
            assembly: false,
            drawings: false,
            odb: false,
            ipc2581: false,
        },
        ..FabricationOptions::default()
    };
    let set = fabrication::generate(&snapshot, &opts, &Default::default())?;

    // Must emit span-separated Excellon files — NEVER a collapsed plated.drl!
    assert!(
        !set.files.iter().any(|f| f.name == "hdi_panel-plated.drl"),
        "HDI panel must not collapse spans into plated.drl"
    );
    let pth_file = set
        .files
        .iter()
        .find(|f| f.name == "hdi_panel-PTH.drl")
        .ok_or("missing hdi_panel-PTH.drl")?;
    let blind_file = set
        .files
        .iter()
        .find(|f| f.name == "hdi_panel-L1-L2-blind.drl")
        .ok_or("missing hdi_panel-L1-L2-blind.drl")?;
    let buried_file = set
        .files
        .iter()
        .find(|f| f.name == "hdi_panel-L2-L3-buried.drl")
        .ok_or("missing hdi_panel-L2-L3-buried.drl")?;

    let pth_text = std::str::from_utf8(&pth_file.bytes)?;
    let blind_text = std::str::from_utf8(&blind_file.bytes)?;
    let buried_text = std::str::from_utf8(&buried_file.bytes)?;
    assert!(pth_text.contains("TF.FileFunction,Plated,1,4,PTH"));
    assert!(blind_text.contains("TF.FileFunction,Plated,1,2,Blind"));
    assert!(buried_text.contains("TF.FileFunction,Plated,2,3,Buried"));

    let pth_parsed = excellon::parse(pth_text)?;
    let blind_parsed = excellon::parse(blind_text)?;
    let buried_parsed = excellon::parse(buried_text)?;
    assert_eq!(blind_parsed.hits.len(), 2, "2 slots x 1 blind via");
    assert_eq!(buried_parsed.hits.len(), 2, "2 slots x 1 buried via");
    let hit_pt = |h: &excellon::Hit| match *h {
        excellon::Hit::Round { at, .. } | excellon::Hit::Slot { from: at, .. } => at,
    };
    // Blind & buried coordinates must NOT appear in full-stack PTH.drl.
    for b_hit in &blind_parsed.hits {
        let bp = hit_pt(b_hit);
        assert!(
            !pth_parsed.hits.iter().any(|p| {
                let pp = hit_pt(p);
                (pp[0] - bp[0]).hypot(pp[1] - bp[1]) < 0.002
            }),
            "blind via hit leaked into L1-L4 PTH.drl"
        );
    }
    for u_hit in &buried_parsed.hits {
        let up = hit_pt(u_hit);
        assert!(
            !pth_parsed.hits.iter().any(|p| {
                let pp = hit_pt(p);
                (pp[0] - up[0]).hypot(pp[1] - up[1]) < 0.002
            }),
            "buried via hit leaked into L1-L4 PTH.drl"
        );
    }

    // Clean panel readback passes with 0 mismatches.
    let pairs: Vec<(String, Vec<u8>)> = set
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    let found = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &set.identity,
            drawing: None,
        },
        &pairs,
        &mut |_| true,
    )?;
    assert!(found.is_empty(), "panel readback mismatches: {found:?}");

    // Negative mutation test: move a blind via hit from L1-L2-blind.drl into L1-L4 PTH.drl.
    let blind_hit_line = blind_text
        .lines()
        .find(|l| l.starts_with('X'))
        .ok_or("no hit line in blind drl")?
        .to_owned();
    let mut mutated_pairs = pairs.clone();
    for (name, bytes) in &mut mutated_pairs {
        if name == "hdi_panel-L1-L2-blind.drl" {
            let text = String::from_utf8(bytes.clone())?;
            let removed = text.replacen(&format!("{blind_hit_line}\n"), "", 1);
            *bytes = removed.into_bytes();
        } else if name == "hdi_panel-PTH.drl" {
            let text = String::from_utf8(bytes.clone())?;
            let injected = text.replacen("T0\nM30\n", &format!("{blind_hit_line}\nT0\nM30\n"), 1);
            *bytes = injected.into_bytes();
        }
    }
    let bad = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &set.identity,
            drawing: None,
        },
        &mutated_pairs,
        &mut |_| true,
    )?;
    assert!(
        bad.iter().any(|m| m.file == "hdi_panel-PTH.drl")
            && bad.iter().any(|m| m.file == "hdi_panel-L1-L2-blind.drl"),
        "panel readback MUST reject blind via moved into L1-L4 PTH.drl, got: {bad:?}"
    );

    // 2. Mixed panel: 4-layer HDI board + 4-layer companion board.
    let hdi_board = make_four_layer_hdi_board(40.0, 30.0)?;
    let mut companion = make_board(30.0, 30.0, false)?;
    companion.stackup = Stackup::preset(4)?;

    let inputs = [
        MixedBoardInput {
            id: "hdi",
            prefix: "B1",
            title: Some("HDI Board"),
            project_path: None,
            project: &hdi_board,
            count: 2,
        },
        MixedBoardInput {
            id: "comp",
            prefix: "B2",
            title: Some("Companion"),
            project_path: None,
            project: &companion,
            count: 1,
        },
    ];
    let suggestion = mixed_panel::suggest_mixed(&inputs, &MixedPanelSuggestRequest::default())?;
    let mut board_map = BTreeMap::new();
    board_map.insert("hdi".to_owned(), &hdi_board);
    board_map.insert("comp".to_owned(), &companion);

    let mixed_opts = FabricationOptions {
        base_name: Some("mixed_hdi".into()),
        outputs: Outputs {
            gerber: true,
            drill: true,
            assembly: true,
            drawings: false,
            odb: false,
            ipc2581: false,
        },
        ..FabricationOptions::default()
    };
    let (identity, mixed_files) = mixed_panel::generate_mixed_panel_set(
        &board_map,
        &suggestion.resolved,
        &suggestion.spec,
        &mixed_opts,
        "mixed_hdi",
    )?;
    assert!(
        !mixed_files.iter().any(|f| f.name == "mixed_hdi-plated.drl"),
        "mixed HDI panel must not collapse spans into plated.drl"
    );
    let mixed_blind = mixed_files
        .iter()
        .find(|f| f.name == "mixed_hdi-L1-L2-blind.drl")
        .ok_or("missing mixed_hdi-L1-L2-blind.drl")?;
    let mixed_buried = mixed_files
        .iter()
        .find(|f| f.name == "mixed_hdi-L2-L3-buried.drl")
        .ok_or("missing mixed_hdi-L2-L3-buried.drl")?;
    let mixed_blind_text = std::str::from_utf8(&mixed_blind.bytes)?;
    let mixed_buried_text = std::str::from_utf8(&mixed_buried.bytes)?;
    assert!(mixed_blind_text.contains("TF.FileFunction,Plated,1,2,Blind"));
    assert!(mixed_buried_text.contains("TF.FileFunction,Plated,2,3,Buried"));
    assert_eq!(excellon::parse(mixed_blind_text)?.hits.len(), 2);
    assert_eq!(excellon::parse(mixed_buried_text)?.hits.len(), 2);

    // Internal mixed-panel ODB++ emitter still preserves span drill layers.
    let stackup = mixed_panel::resolve_mixed_panel_stackup(
        &board_map,
        suggestion
            .resolved
            .slots
            .iter()
            .map(|s| s.board_id.as_str()),
    )?;
    let mixed_odb = crate::fabrication::odb::mixed_panel_archive_file(
        &stackup,
        &board_map,
        &suggestion.resolved,
        &identity,
        &mixed_opts,
        "mixed_hdi",
    )?;
    let archive = odb::parse_tgz(&mixed_odb.bytes)?;
    assert!(
        archive
            .matrix
            .layers
            .iter()
            .any(|l| l.name == "drill_l1_l2_blind")
    );
    assert!(
        archive
            .matrix
            .layers
            .iter()
            .any(|l| l.name == "drill_l2_l3_buried")
    );

    // Clean mixed-panel readback passes with 0 mismatches.
    let mixed_pairs: Vec<(String, Vec<u8>)> = mixed_files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    let mixed_found = readback::check_mixed_panel(
        &board_map,
        &suggestion.resolved,
        &mixed_opts,
        &identity,
        "mixed_hdi",
        &mixed_pairs,
        &mut |_| true,
    )?;
    assert!(
        mixed_found.is_empty(),
        "mixed panel readback mismatches: {mixed_found:?}"
    );

    // Negative mutation test on mixed panel: move blind hit into L1-L4 PTH.drl.
    let mixed_blind_hit = mixed_blind_text
        .lines()
        .find(|l| l.starts_with('X'))
        .ok_or("no hit line in mixed blind drl")?
        .to_owned();
    let mut mixed_mutated = mixed_pairs;
    for (name, bytes) in &mut mixed_mutated {
        if name == "mixed_hdi-L1-L2-blind.drl" {
            let text = String::from_utf8(bytes.clone())?;
            *bytes = text
                .replacen(&format!("{mixed_blind_hit}\n"), "", 1)
                .into_bytes();
        } else if name == "mixed_hdi-PTH.drl" {
            let text = String::from_utf8(bytes.clone())?;
            *bytes = text
                .replacen("T0\nM30\n", &format!("{mixed_blind_hit}\nT0\nM30\n"), 1)
                .into_bytes();
        }
    }
    let mixed_bad = readback::check_mixed_panel(
        &board_map,
        &suggestion.resolved,
        &mixed_opts,
        &identity,
        "mixed_hdi",
        &mixed_mutated,
        &mut |_| true,
    )?;
    assert!(
        mixed_bad.iter().any(|m| m.file == "mixed_hdi-PTH.drl")
            && mixed_bad
                .iter()
                .any(|m| m.file == "mixed_hdi-L1-L2-blind.drl"),
        "mixed-panel readback MUST reject blind via moved into L1-L4 PTH.drl, got: {mixed_bad:?}"
    );
    Ok(())
}

/// D6 regression (a): swapping board IDs `("a", "b")` vs `("z", "b")` when
/// participating boards disagree on `mask_top` MUST yield an identical,
/// order-independent refusal rather than silently dropping solder mask based on
/// sorted `BTreeMap` key order.
#[test]
fn mixed_panel_stackup_refuses_conflicting_mask_order_independently() -> Fallible<()> {
    let masked = Engine::showcase()?.project().clone();
    let mut unmasked = Engine::showcase()?.project().clone();
    unmasked.stackup.mask_top = false;

    let run_pair = |id_masked: &str, id_unmasked: &str| -> Fallible<(Option<String>, String)> {
        let inputs = [
            MixedBoardInput {
                id: id_masked,
                prefix: id_masked,
                title: None,
                project_path: None,
                project: &masked,
                count: 1,
            },
            MixedBoardInput {
                id: id_unmasked,
                prefix: id_unmasked,
                title: None,
                project_path: None,
                project: &unmasked,
                count: 1,
            },
        ];
        let err = mixed_panel::suggest_mixed(&inputs, &MixedPanelSuggestRequest::default())
            .err()
            .ok_or("expected stackup_mismatch refusal")?;
        Ok((err.rule().map(str::to_owned), err.to_string()))
    };

    let (rule_ab, msg_ab) = run_pair("a", "b")?;
    let (rule_zb, msg_zb) = run_pair("z", "b")?;
    assert_eq!(
        rule_ab.as_deref(),
        Some("fabrication.mixed_panel.stackup_mismatch")
    );
    assert!(
        msg_ab.contains("mask_top"),
        "expected mask_top mismatch message for (a, b), got: {msg_ab}"
    );
    assert_eq!(
        (rule_ab, msg_ab),
        (rule_zb, msg_zb),
        "refusal must be identical regardless of sorted board ID order"
    );

    // Direct `resolve_mixed_panel_stackup` must also refuse identically under ID swap.
    let mut map_ab = BTreeMap::new();
    map_ab.insert("a".to_owned(), &masked);
    map_ab.insert("b".to_owned(), &unmasked);
    let mut map_zb = BTreeMap::new();
    map_zb.insert("z".to_owned(), &masked);
    map_zb.insert("b".to_owned(), &unmasked);
    let r_ab = mixed_panel::resolve_mixed_panel_stackup(&map_ab, ["a", "b"])
        .err()
        .ok_or("expected (a, b) stackup refusal")?;
    let r_zb = mixed_panel::resolve_mixed_panel_stackup(&map_zb, ["b", "z"])
        .err()
        .ok_or("expected (z, b) stackup refusal")?;
    assert_eq!(r_ab.rule(), r_zb.rule());
    assert_eq!(r_ab.to_string(), r_zb.to_string());
    Ok(())
}

/// D6 regression (b): two 2-layer boards with incompatible total board
/// thickness (`1.6 mm` vs `0.8 mm`) MUST be refused explicitly even though they
/// have the same copper layer count.
#[test]
fn mixed_panel_stackup_refuses_incompatible_board_thickness() -> Fallible<()> {
    let thick_16 = Engine::default().project().clone();
    let mut thin_08 = Engine::default().project().clone();
    assert_eq!(thick_16.stackup.copper.len(), 2);
    assert_eq!(thin_08.stackup.dielectrics.len(), 1);
    // Reduce core thickness so total board thickness drops from ~1.6 mm to ~0.8 mm.
    let target_core_mm = (0.8
        - thin_08
            .stackup
            .copper
            .iter()
            .map(|c| c.thickness_mm())
            .sum::<f64>())
    .max(0.1);
    thin_08.stackup.dielectrics[0].thickness_nm = Nm::from_mm_f64_rounded(target_core_mm)?;
    assert!((thick_16.stackup.thickness_mm() - thin_08.stackup.thickness_mm()).abs() > 0.5);

    let inputs = [
        MixedBoardInput {
            id: "thick",
            prefix: "B1",
            title: None,
            project_path: None,
            project: &thick_16,
            count: 1,
        },
        MixedBoardInput {
            id: "thin",
            prefix: "B2",
            title: None,
            project_path: None,
            project: &thin_08,
            count: 1,
        },
    ];
    let err = mixed_panel::suggest_mixed(&inputs, &MixedPanelSuggestRequest::default())
        .err()
        .ok_or("expected 1.6 mm vs 0.8 mm mixed panel to be refused")?;
    assert_eq!(err.rule(), Some("fabrication.mixed_panel.stackup_mismatch"));
    assert!(
        err.to_string().contains("thickness"),
        "expected thickness incompatibility refusal, got: {err}"
    );
    Ok(())
}

/// D6 extended regression: participating boards MUST agree on `pad_finish`
/// (ENIG vs HASL), `mask_colour` (Black vs Green), and `rules.profile`
/// (e.g. JLCPCB vs AISLER) in an order-independent way, while matching
/// fabrication/profile settings (including all `None` profiles) pass.
#[test]
fn mixed_panel_stackup_refuses_conflicting_finish_colour_and_profile() -> Fallible<()> {
    let base = Engine::showcase()?.project().clone();

    let assert_order_independent_refusal =
        |other: &crate::model::Project, needle: &str| -> Fallible<()> {
            let run_pair = |id1: &str, id2: &str| -> Fallible<(Option<String>, String)> {
                let inputs = [
                    MixedBoardInput {
                        id: id1,
                        prefix: id1,
                        title: None,
                        project_path: None,
                        project: &base,
                        count: 1,
                    },
                    MixedBoardInput {
                        id: id2,
                        prefix: id2,
                        title: None,
                        project_path: None,
                        project: other,
                        count: 1,
                    },
                ];
                let err = mixed_panel::suggest_mixed(&inputs, &MixedPanelSuggestRequest::default())
                    .err()
                    .ok_or_else(|| format!("expected refusal containing '{needle}'"))?;
                Ok((err.rule().map(str::to_owned), err.to_string()))
            };
            let (rule_ab, msg_ab) = run_pair("a", "b")?;
            let (rule_zb, msg_zb) = run_pair("z", "b")?;
            assert_eq!(
                rule_ab.as_deref(),
                Some("fabrication.mixed_panel.stackup_mismatch")
            );
            assert!(
                msg_ab.contains(needle),
                "expected stackup_mismatch mentioning '{needle}', got: {msg_ab}"
            );
            assert_eq!(
                (rule_ab, msg_ab),
                (rule_zb, msg_zb),
                "refusal for '{needle}' must be identical under board ID permutation"
            );
            Ok(())
        };

    // (a) Differing pad_finish (ENIG vs HASL)
    let mut hasl = base.clone();
    hasl.fabrication.pad_finish = if base.fabrication.pad_finish == crate::model::PadFinish::Enig {
        crate::model::PadFinish::Hasl
    } else {
        crate::model::PadFinish::Enig
    };
    assert_order_independent_refusal(&hasl, "pad finish")?;

    // (b) Differing mask_colour (Black vs Green)
    let mut black_mask = base.clone();
    black_mask.fabrication.mask_colour =
        if base.fabrication.mask_colour == crate::model::MaskColour::Black {
            crate::model::MaskColour::Green
        } else {
            crate::model::MaskColour::Black
        };
    assert_order_independent_refusal(&black_mask, "solder mask colour")?;

    // (c) Differing fab profile (JLCPCB vs AISLER)
    let mut jlcpcb_prof = crate::rules::fixtures::prototype()?;
    jlcpcb_prof.id = "jlcpcb-4l".into();
    jlcpcb_prof.name = "JLCPCB 4-Layer".into();
    let mut aisler_prof = crate::rules::fixtures::prototype()?;
    aisler_prof.id = "aisler-4l".into();
    aisler_prof.name = "AISLER 4-Layer".into();

    let mut b_jlc = base.clone();
    b_jlc.rules.profile = Some(jlcpcb_prof);
    let mut b_aisler = base.clone();
    b_aisler.rules.profile = Some(aisler_prof);
    let run_profiles = |id1: &str, id2: &str| -> Fallible<(Option<String>, String)> {
        let inputs = [
            MixedBoardInput {
                id: id1,
                prefix: id1,
                title: None,
                project_path: None,
                project: &b_jlc,
                count: 1,
            },
            MixedBoardInput {
                id: id2,
                prefix: id2,
                title: None,
                project_path: None,
                project: &b_aisler,
                count: 1,
            },
        ];
        let err = mixed_panel::suggest_mixed(&inputs, &MixedPanelSuggestRequest::default())
            .err()
            .ok_or("expected differing fab profile refusal")?;
        Ok((err.rule().map(str::to_owned), err.to_string()))
    };
    let (pr_ab, pm_ab) = run_profiles("a", "b")?;
    let (pr_zb, pm_zb) = run_profiles("z", "b")?;
    assert_eq!(
        pr_ab.as_deref(),
        Some("fabrication.mixed_panel.stackup_mismatch")
    );
    assert!(
        pm_ab.contains("fab profile"),
        "expected fab profile mismatch, got: {pm_ab}"
    );
    assert_eq!(
        (pr_ab, pm_ab),
        (pr_zb, pm_zb),
        "profile refusal must be order-independent"
    );

    // (d) Identical fabrication + all-None profiles passes cleanly.
    let mut none_a = base.clone();
    none_a.rules.profile = None;
    let none_b = none_a.clone();
    let ok_inputs = [
        MixedBoardInput {
            id: "a",
            prefix: "B1",
            title: None,
            project_path: None,
            project: &none_a,
            count: 1,
        },
        MixedBoardInput {
            id: "b",
            prefix: "B2",
            title: None,
            project_path: None,
            project: &none_b,
            count: 1,
        },
    ];
    let suggestion = mixed_panel::suggest_mixed(&ok_inputs, &MixedPanelSuggestRequest::default())?;
    assert_eq!(suggestion.distinct_boards, 2);
    Ok(())
}
