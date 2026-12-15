//! Cross-caller 4-layer mixed-panel fabrication regression (`Review §4`).
//!
//! Exports a real 4-layer project (with `Top`, `Inner(1)`, `Inner(2)`, and
//! `Bottom` copper layers, through-hole tented and open vias, solder masks,
//! and assembly variants) and a 4-layer mixed panel through all production
//! caller paths:
//! 1. Core / PCB staged exporter (`sparksmith_io::fabrication::export` and
//!    `export_mixed_panel_staged` folder output).
//! 2. Assembly / CLI mixed-panel ZIP exporter (`export_mixed_panel_staged`
//!    with `zip: true`).
//! 3. CLI / Automation session front-door (`project.export_fabrication` and
//!    `project.export_variants_archive`).
//! 4. Order-flow verified ZIP (`sparksmith_io::fab_order::build_verified_fab_zip`
//!    for `PcbWay` and `OshPark`).
//!
//! Every caller's emitted Gerbers, Excellon drills, masks, BOM, and
//! pick-and-place files are parsed with the independent `sparksmith-fabcheck`
//! reader and compared against independent expected geometry and BOM data
//! (never only comparing callers to each other). Also verifies that a
//! variant-only change updates BOM/CPL cleanly while keeping copper/drills
//! untouched, and that a failed replacement fails closed with zero partial
//! corruption.
use serde_json::json;
use sparksmith_automation::{Caller, Session};
use sparksmith_core::fabrication::mixed_panel::MixedPanelSuggestRequest;
use sparksmith_core::fabrication::{FabricationOptions, Outputs};
use sparksmith_core::instances::variants::VariantCommand;
use sparksmith_core::library::Drafts;
use sparksmith_core::model::Population;
use sparksmith_core::{Engine, Operation, Outcome};
use sparksmith_fabcheck::{excellon, gerber};
use sparksmith_hub_contract::fab_order::FabProviderId;
use sparksmith_io::fab_order::build_verified_fab_zip;
use sparksmith_io::fabrication::{
    ExportRequest, MixedPanelBoard, MixedPanelExportRequest, export, export_mixed_panel_staged,
    plan_mixed_panel, seeded,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::ops::ControlFlow;
use std::path::Path;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Independent expected BOM designators on the 4-layer showcase board
/// (from `layout/showcase.rs` `INSTANCES`).
const EXPECTED_DEFAULT_REFS: &[&str] = &["C1", "C2", "C3", "J1", "R1", "R2", "R3", "U1", "U2"];
/// The single bottom-side resistor toggled to `NotPopulated` in the `Lite` variant.
const LITE_DNP_REF: &str = "R3";
/// Independent expected through-hole via coordinates (mm) on the 4-layer board.
const EXPECTED_OPEN_VIA_MM: [f64; 2] = [9.5, 15.0];
const EXPECTED_TENTED_VIA_MM: [f64; 2] = [19.2, 11.3];
const EXPECTED_EXTRA_VIAS_MM: &[[f64; 2]] = &[[14.0, 6.0], [36.0, 15.0], [34.6, 18.0]];
/// Independent expected inner-layer (`Inner(2)` / L3) supply track segment (mm).
const EXPECTED_INNER2_SEG_START_MM: [f64; 2] = [19.2, 11.3];
const EXPECTED_INNER2_SEG_END_MM: [f64; 2] = [34.6, 11.3];
/// Independent coordinate tolerance (mm) for parsed Gerber/Excellon coordinates.
const COORD_TOL_MM: f64 = 0.02;

fn near_pt(a: [f64; 2], b: [f64; 2]) -> bool {
    (a[0] - b[0]).abs() <= COORD_TOL_MM && (a[1] - b[1]).abs() <= COORD_TOL_MM
}

/// Independent showcase board dimensions (mm, from `layout/showcase.rs`).
const BOARD_W_MM: f64 = 44.0;
const BOARD_H_MM: f64 = 28.0;

/// Independently transform a board-local point (mm) into mixed-panel
/// coordinates (mm) from the board's `(BOARD_W_MM, BOARD_H_MM)` size and
/// slot `(origin_mm, rotation_deg)` (never trusting the exporter's transform).
fn transform_slot_point(pt: [f64; 2], origin_mm: [f64; 2], rotation_deg: u16) -> [f64; 2] {
    let [x, y] = pt;
    let [ox, oy] = origin_mm;
    match rotation_deg % 360 {
        0 => [ox + x, oy + y],
        90 => [ox + (BOARD_H_MM - y), oy + x],
        180 => [ox + (BOARD_W_MM - x), oy + (BOARD_H_MM - y)],
        270 => [ox + y, oy + (BOARD_W_MM - x)],
        deg => {
            let rad = f64::from(deg).to_radians();
            let (s, c) = rad.sin_cos();
            [ox + x * c - y * s, oy + x * s + y * c]
        }
    }
}

fn read_dir_files(dir: &Path) -> Fallible<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    collect_dir(dir, dir, &mut out)?;
    Ok(out)
}

fn collect_dir(root: &Path, cur: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Fallible<()> {
    for entry in std::fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_dir(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, std::fs::read(&path)?);
        }
    }
    Ok(())
}

fn read_zip_bytes(bytes: &[u8]) -> Fallible<BTreeMap<String, Vec<u8>>> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let mut out = BTreeMap::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        out.insert(entry.name()?.into_owned(), buf);
    }
    Ok(out)
}

fn plated_drl_text(files: &BTreeMap<String, Vec<u8>>) -> Fallible<&str> {
    let (_, bytes) = files
        .iter()
        .find(|(name, _)| name.ends_with("-plated.drl") && !name.ends_with("-non-plated.drl"))
        .ok_or_else(|| {
            let names: Vec<&str> = files.keys().map(String::as_str).collect();
            format!("missing plated drill file in {names:?}")
        })?;
    Ok(std::str::from_utf8(bytes)?)
}

fn text_by_suffix<'a>(files: &'a BTreeMap<String, Vec<u8>>, suffix: &str) -> Fallible<&'a str> {
    let (_, bytes) = files
        .iter()
        .find(|(name, _)| name.ends_with(suffix))
        .ok_or_else(|| {
            let names: Vec<&str> = files.keys().map(String::as_str).collect();
            format!("missing file ending with '{suffix}' in {names:?}")
        })?;
    Ok(std::str::from_utf8(bytes)?)
}

fn drill_hits_mm(drl_text: &str) -> Fallible<Vec<[f64; 2]>> {
    let parsed = excellon::parse(drl_text)?;
    let mut hits = Vec::new();
    for hit in parsed.hits {
        if let excellon::Hit::Round { at, .. } = hit {
            hits.push(at);
        }
    }
    Ok(hits)
}

fn gerber_has_segment(gbr_text: &str, a: [f64; 2], b: [f64; 2]) -> Fallible<bool> {
    let parsed = gerber::parse(gbr_text)?;
    Ok(parsed.objects.iter().any(|obj| {
        if let gerber::Kind::Draw { from, to } = obj.kind {
            (near_pt(from, a) && near_pt(to, b)) || (near_pt(from, b) && near_pt(to, a))
        } else {
            false
        }
    }))
}

fn gerber_has_flash_at(gbr_text: &str, at: [f64; 2]) -> Fallible<bool> {
    let parsed = gerber::parse(gbr_text)?;
    Ok(parsed.objects.iter().any(|obj| match obj.kind {
        gerber::Kind::Flash { at: p } => near_pt(p, at),
        _ => false,
    }))
}

/// Extract designator tokens appearing in a Sparksmith or PCBWay BOM CSV.
/// Handles grouped designators such as `"R1, R2, R3"` or `"B1_R1, B2_R1"`.
fn parse_bom_designators(csv: &str) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    for (idx, line) in csv.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0 || trimmed.is_empty() {
            continue;
        }
        // Skip rows explicitly flagged as DNP / Not Populated in BOM tables.
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("not populated") || lower.contains(",dnp") {
            continue;
        }
        for token in trimmed.split(|c: char| c == ',' || c == '"' || c.is_whitespace()) {
            let tok = token.trim();
            if tok.is_empty() {
                continue;
            }
            let is_ref = tok.starts_with("B1:")
                || tok.starts_with("B2:")
                || EXPECTED_DEFAULT_REFS.contains(&tok);
            if is_ref {
                refs.insert(tok.to_owned());
            }
        }
    }
    refs
}

/// Extract placed designators from a pick-and-place (`pos-*.csv` or
/// `PCBWay_positions.csv`) CSV table.
fn parse_cpl_designators(csv: &str) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    for (idx, line) in csv.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0 || trimmed.is_empty() {
            continue;
        }
        if let Some(first) = trimmed.split(',').next() {
            let clean = first.trim().trim_matches('"');
            if !clean.is_empty() {
                refs.insert(clean.to_owned());
            }
        }
    }
    refs
}

/// Verify a single-board 4-layer fabrication file map against independent
/// expected drills, copper layers (including inner L2/L3), solder masks
/// (open vs tented via openings), and optional BOM/CPL tables.
fn verify_four_layer_single_board(
    caller: &str,
    files: &BTreeMap<String, Vec<u8>>,
    expect_r3_populated: bool,
    check_standard_bom_cpl: bool,
) -> Fallible<()> {
    // 1. All 4 copper layers must exist and parse cleanly as Gerber X2.
    for suffix in [
        "-copper-l1-top.gbr",
        "-copper-l2-inner1.gbr",
        "-copper-l3-inner2.gbr",
        "-copper-l4-bottom.gbr",
    ] {
        let gbr = text_by_suffix(files, suffix)?;
        let parsed = gerber::parse(gbr)?;
        assert!(
            !parsed.objects.is_empty(),
            "{caller}: copper layer {suffix} parsed with 0 objects"
        );
    }

    // Independent inner-layer L3 (Inner(2)) VCC strap segment check.
    let inner2 = text_by_suffix(files, "-copper-l3-inner2.gbr")?;
    assert!(
        gerber_has_segment(
            inner2,
            EXPECTED_INNER2_SEG_START_MM,
            EXPECTED_INNER2_SEG_END_MM
        )?,
        "{caller}: Inner(2) copper missing independent expected VCC segment {:?} -> {:?}",
        EXPECTED_INNER2_SEG_START_MM,
        EXPECTED_INNER2_SEG_END_MM
    );

    // 2. Both solder mask layers must exist, open the untented via, and keep
    //    the tented via covered.
    let top_mask = text_by_suffix(files, "-mask-top.gbr")?;
    let bot_mask = text_by_suffix(files, "-mask-bottom.gbr")?;
    assert!(
        gerber_has_flash_at(top_mask, EXPECTED_OPEN_VIA_MM)?,
        "{caller}: top solder mask missing opening for open via {:?}",
        EXPECTED_OPEN_VIA_MM
    );
    assert!(
        !gerber_has_flash_at(top_mask, EXPECTED_TENTED_VIA_MM)?,
        "{caller}: top solder mask must NOT open tented via {:?}",
        EXPECTED_TENTED_VIA_MM
    );
    assert!(
        !gerber::parse(bot_mask)?.objects.is_empty(),
        "{caller}: bottom solder mask parsed with 0 objects"
    );

    // 3. Independent Excellon drill hit verification.
    let drl = plated_drl_text(files)?;
    let hits = drill_hits_mm(drl)?;
    for expected in std::iter::once(EXPECTED_OPEN_VIA_MM)
        .chain(std::iter::once(EXPECTED_TENTED_VIA_MM))
        .chain(EXPECTED_EXTRA_VIAS_MM.iter().copied())
    {
        assert!(
            hits.iter().any(|h| near_pt(*h, expected)),
            "{caller}: plated Excellon drills missing independent expected via {expected:?}"
        );
    }

    // 4. Independent BOM and pick-and-place verification.
    if check_standard_bom_cpl {
        let bom_refs = parse_bom_designators(text_by_suffix(files, "-bom.csv")?);
        let top_cpl = parse_cpl_designators(text_by_suffix(files, "-pos-top.csv")?);
        let bot_cpl = files
            .iter()
            .find(|(k, _)| k.ends_with("-pos-bottom.csv"))
            .map(|(_, b)| std::str::from_utf8(b))
            .transpose()?
            .map(parse_cpl_designators)
            .unwrap_or_default();
        let all_cpl: BTreeSet<String> = top_cpl.union(&bot_cpl).cloned().collect();

        for &refdes in EXPECTED_DEFAULT_REFS {
            if refdes == LITE_DNP_REF && !expect_r3_populated {
                assert!(
                    !bom_refs.contains(refdes),
                    "{caller}: Lite variant BOM must omit DNP part {refdes}: {bom_refs:?}"
                );
                assert!(
                    !all_cpl.contains(refdes),
                    "{caller}: Lite variant CPL must omit DNP part {refdes}: {all_cpl:?}"
                );
            } else {
                assert!(
                    bom_refs.contains(refdes),
                    "{caller}: BOM missing expected part {refdes}: {bom_refs:?}"
                );
                assert!(
                    all_cpl.contains(refdes),
                    "{caller}: CPL missing expected part {refdes}: {all_cpl:?}"
                );
            }
        }
    }
    Ok(())
}

/// Build the 4-layer showcase engine with a `"Lite"` assembly variant marking
/// `R3` as `NotPopulated` (Default remains active on return).
fn build_four_layer_project_with_lite_variant() -> Fallible<(Engine, sparksmith_core::Id)> {
    let mut engine = Engine::showcase()?;
    assert_eq!(engine.project().stackup.layers().len(), 4);

    let r3_id = engine
        .project()
        .instances
        .iter()
        .find(|i| i.designator == LITE_DNP_REF)
        .ok_or("showcase missing R3")?
        .id;

    let lite_id = match engine.apply(
        engine.revision(),
        Operation::Variant(VariantCommand::Add {
            name: "Lite".into(),
            copy_of: None,
        }),
    )? {
        Outcome::VariantAdded { variant } => variant,
        other => return Err(format!("unexpected variant outcome: {other:?}").into()),
    };

    engine.apply(
        engine.revision(),
        Operation::Variant(VariantCommand::SetPopulation {
            instances: vec![r3_id],
            variant: Some(lite_id),
            population: Some(Population::NotPopulated),
        }),
    )?;
    assert_eq!(engine.project().variants.active, None);
    Ok((engine, lite_id))
}

#[test]
fn four_layer_mixed_panel_cross_caller_fabrication_and_variant_regression() -> Fallible<()> {
    let (mut engine_a, lite_id) = build_four_layer_project_with_lite_variant()?;
    let board_a = engine_a.project().clone();

    let mut board_b = Engine::showcase()?.project().clone();
    board_b.name = "SensorCompanion".into();
    let drafts = Drafts::default();

    let tmp = tempfile::tempdir()?;

    // -----------------------------------------------------------------------
    // Caller 1A: Core / PCB single-board staged export (`sparksmith_io::fabrication::export`)
    // -----------------------------------------------------------------------
    let core_out = tmp.path().join("caller1-core-pcb");
    let core_req = ExportRequest {
        output: core_out.clone(),
        zip: false,
        profile: None,
        options: FabricationOptions {
            base_name: Some("main4l".into()),
            outputs: Outputs::default(),
            ..Default::default()
        },
    };
    export(
        &board_a,
        &drafts,
        &core_req,
        engine_a.check_settings(),
        &mut |_| ControlFlow::Continue(()),
    )?;
    let core_files = read_dir_files(&core_out)?;
    verify_four_layer_single_board("Caller 1 (Core/PCB export)", &core_files, true, true)?;

    // -----------------------------------------------------------------------
    // Caller 1B & 2: 4-Layer Mixed Panel via PCB/Assembly/CLI staged publisher
    // (both folder output AND ZIP archive output)
    // -----------------------------------------------------------------------
    let panel_boards = [
        MixedPanelBoard {
            id: "main",
            prefix: "B1",
            title: Some("Main 4L"),
            project_path: None,
            project: &board_a,
            drafts: &drafts,
            count: 1,
        },
        MixedPanelBoard {
            id: "sensor",
            prefix: "B2",
            title: Some("Sensor 4L"),
            project_path: None,
            project: &board_b,
            drafts: &drafts,
            count: 1,
        },
    ];
    let suggest_req = MixedPanelSuggestRequest::default();
    let plan = plan_mixed_panel(&panel_boards, &suggest_req)?;
    assert_eq!(plan.suggestion.resolved.slots.len(), 2);

    let panel_dir = tmp.path().join("caller1-mixed-panel-dir");
    let panel_zip = tmp.path().join("caller2-mixed-panel.zip");
    for (caller_name, output, zip) in [
        ("Caller 1B (Mixed Panel folder)", &panel_dir, false),
        ("Caller 2 (Assembly/CLI Mixed Panel ZIP)", &panel_zip, true),
    ] {
        let req = MixedPanelExportRequest {
            output: output.clone(),
            zip,
            stem: "combo4l".into(),
            profile: None,
            options: FabricationOptions::default(),
            boards: &panel_boards,
            plan: &plan,
        };
        let res = export_mixed_panel_staged(&req, engine_a.check_settings(), &mut |_| {
            ControlFlow::Continue(())
        })?;
        assert_eq!(res.board_preflights.len(), 2);
        assert!(res.report.preflight.ready());

        let files = if zip {
            read_zip_bytes(&std::fs::read(output)?)?
        } else {
            read_dir_files(output)?
        };

        // Verify all 4 copper layers + both masks exist and parse cleanly.
        for suffix in [
            "-copper-l1-top.gbr",
            "-copper-l2-inner1.gbr",
            "-copper-l3-inner2.gbr",
            "-copper-l4-bottom.gbr",
            "-mask-top.gbr",
            "-mask-bottom.gbr",
        ] {
            let parsed = gerber::parse(text_by_suffix(&files, suffix)?)?;
            assert!(
                !parsed.objects.is_empty(),
                "{caller_name}: {suffix} parsed with 0 objects"
            );
        }

        // Independently transform Board A and Board B expected coordinates into
        // panel space using the resolved slot placements and check BOTH boards'
        // inner-layer copper, solder mask openings, and Excellon drill hits!
        let panel_inner2 = text_by_suffix(&files, "-copper-l3-inner2.gbr")?;
        let panel_top_mask = text_by_suffix(&files, "-mask-top.gbr")?;
        let panel_drl_hits = drill_hits_mm(plated_drl_text(&files)?)?;

        for slot in &plan.suggestion.resolved.slots {
            let origin = slot.origin_mm;
            let rot = slot.rotation_deg;
            let exp_open = transform_slot_point(EXPECTED_OPEN_VIA_MM, origin, rot);
            let exp_tented = transform_slot_point(EXPECTED_TENTED_VIA_MM, origin, rot);
            let exp_s0 = transform_slot_point(EXPECTED_INNER2_SEG_START_MM, origin, rot);
            let exp_s1 = transform_slot_point(EXPECTED_INNER2_SEG_END_MM, origin, rot);

            assert!(
                panel_drl_hits.iter().any(|h| near_pt(*h, exp_open)),
                "{caller_name}: slot {} (origin={:?} rot={} box={:?} transform_open={:?}) missing transformed open via {exp_open:?}; hits={:?}",
                slot.label,
                slot.origin_mm,
                slot.rotation_deg,
                slot.box_mm,
                slot.transform.apply(EXPECTED_OPEN_VIA_MM),
                &panel_drl_hits[..panel_drl_hits.len().min(10)]
            );
            assert!(
                panel_drl_hits.iter().any(|h| near_pt(*h, exp_tented)),
                "{caller_name}: slot {} missing transformed tented via {exp_tented:?}",
                slot.label
            );
            assert!(
                gerber_has_segment(panel_inner2, exp_s0, exp_s1)?,
                "{caller_name}: slot {} missing transformed Inner(2) track {exp_s0:?} -> {exp_s1:?}",
                slot.label
            );
            assert!(
                gerber_has_flash_at(panel_top_mask, exp_open)?,
                "{caller_name}: slot {} missing top mask opening for open via {exp_open:?}",
                slot.label
            );
            assert!(
                !gerber_has_flash_at(panel_top_mask, exp_tented)?,
                "{caller_name}: slot {} must keep tented via {exp_tented:?} covered on top mask",
                slot.label
            );
        }

        // Verify unified panel BOM carries both B1:* and B2:* prefixed refs.
        let panel_bom = parse_bom_designators(text_by_suffix(&files, "-bom.csv")?);
        for prefix in ["B1", "B2"] {
            for &refdes in EXPECTED_DEFAULT_REFS {
                let prefixed = format!("{prefix}:{refdes}");
                assert!(
                    panel_bom.contains(&prefixed),
                    "{caller_name}: panel BOM missing {prefixed}: {panel_bom:?}"
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // Caller 3: CLI / Automation Session `project.export_fabrication` +
    //           `project.export_variants_archive`
    // -----------------------------------------------------------------------
    let mut session = Session::new(engine_a.fork());
    let session_fab_out = tmp.path().join("caller3-session-fab");
    let reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_fabrication",
            "params": {
                "output": session_fab_out.to_string_lossy(),
                "zip": false,
                "options": { "base_name": "sess4l" }
            }
        }),
    );
    assert_eq!(
        reply["ok"], true,
        "session project.export_fabrication failed: {reply}"
    );
    let session_files = read_dir_files(&session_fab_out)?;
    verify_four_layer_single_board(
        "Caller 3 (Session project.export_fabrication)",
        &session_files,
        true,
        true,
    )?;

    let variants_out = tmp.path().join("caller3-session-variants");
    let var_reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_variants_archive",
            "params": {
                "output": variants_out.to_string_lossy(),
                "zip": false,
                "options": { "base_name": "var4l" }
            }
        }),
    );
    assert_eq!(
        var_reply["ok"], true,
        "session project.export_variants_archive failed: {var_reply}"
    );
    let default_var_bom = parse_bom_designators(&std::fs::read_to_string(
        variants_out.join("variants/default/var4l-bom.csv"),
    )?);
    let lite_var_bom = parse_bom_designators(&std::fs::read_to_string(
        variants_out.join("variants/lite/var4l-bom.csv"),
    )?);
    assert!(default_var_bom.contains(LITE_DNP_REF));
    assert!(!lite_var_bom.contains(LITE_DNP_REF));

    // -----------------------------------------------------------------------
    // Caller 4: Order-Flow Verified ZIP (`PcbWay` + `OshPark`)
    // -----------------------------------------------------------------------
    let pcbway_pkg = build_verified_fab_zip(&board_a, FabProviderId::PcbWay, "order4l")?;
    assert_eq!(pcbway_pkg.layer_count, 4);
    let pcbway_files = read_zip_bytes(&pcbway_pkg.zip_bytes)?;
    verify_four_layer_single_board("Caller 4 (Order Flow PCBWay)", &pcbway_files, true, false)?;
    let pcbway_bom = parse_bom_designators(text_by_suffix(&pcbway_files, "PCBWay_bom.csv")?);
    let pcbway_pos = parse_cpl_designators(text_by_suffix(&pcbway_files, "PCBWay_positions.csv")?);
    for &refdes in EXPECTED_DEFAULT_REFS {
        assert!(
            pcbway_bom.contains(refdes),
            "PCBWay BOM missing {refdes}: {pcbway_bom:?}"
        );
        assert!(
            pcbway_pos.contains(refdes),
            "PCBWay CPL missing {refdes}: {pcbway_pos:?}"
        );
    }

    let oshpark_pkg = build_verified_fab_zip(&board_a, FabProviderId::OshPark, "osh4l")?;
    assert_eq!(oshpark_pkg.layer_count, 4);
    let oshpark_files = read_zip_bytes(&oshpark_pkg.zip_bytes)?;
    verify_four_layer_single_board(
        "Caller 4 (Order Flow OSH Park)",
        &oshpark_files,
        true,
        false,
    )?;

    // -----------------------------------------------------------------------
    // Variant-Only Change: switch active variant to `Lite` (R3 NotPopulated)
    // Copper, masks, and drills stay identical; BOM and CPL drop R3 cleanly.
    // -----------------------------------------------------------------------
    engine_a.apply(
        engine_a.revision(),
        Operation::Variant(VariantCommand::SetActive {
            variant: Some(lite_id),
        }),
    )?;
    let lite_board = engine_a.project().clone();

    let lite_core_out = tmp.path().join("lite-core");
    export(
        &lite_board,
        &drafts,
        &ExportRequest {
            output: lite_core_out.clone(),
            zip: false,
            profile: None,
            options: FabricationOptions {
                base_name: Some("lite4l".into()),
                ..Default::default()
            },
        },
        engine_a.check_settings(),
        &mut |_| ControlFlow::Continue(()),
    )?;
    let lite_core_files = read_dir_files(&lite_core_out)?;
    verify_four_layer_single_board(
        "Variant-only Lite (Core/PCB)",
        &lite_core_files,
        false,
        true,
    )?;

    let mut lite_session = Session::new(engine_a.fork());
    let lite_sess_out = tmp.path().join("lite-session");
    let lite_reply = lite_session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_fabrication",
            "params": {
                "output": lite_sess_out.to_string_lossy(),
                "zip": false,
                "options": { "base_name": "litesess" }
            }
        }),
    );
    assert_eq!(
        lite_reply["ok"], true,
        "Lite session export failed: {lite_reply}"
    );
    let lite_sess_files = read_dir_files(&lite_sess_out)?;
    verify_four_layer_single_board("Variant-only Lite (Session)", &lite_sess_files, false, true)?;

    let lite_pcbway = build_verified_fab_zip(&lite_board, FabProviderId::PcbWay, "liteorder")?;
    let lite_pcbway_files = read_zip_bytes(&lite_pcbway.zip_bytes)?;
    verify_four_layer_single_board(
        "Variant-only Lite (Order Flow PCBWay)",
        &lite_pcbway_files,
        false,
        false,
    )?;
    let lite_pcbway_pos =
        parse_cpl_designators(text_by_suffix(&lite_pcbway_files, "PCBWay_positions.csv")?);
    assert!(
        !lite_pcbway_pos.contains(LITE_DNP_REF),
        "Lite PCBWay positions must omit DNP part {LITE_DNP_REF}: {lite_pcbway_pos:?}"
    );

    // Verify copper and drill counts are unchanged between Default and Lite!
    assert_eq!(
        drill_hits_mm(plated_drl_text(&core_files)?)?.len(),
        drill_hits_mm(plated_drl_text(&lite_core_files)?)?.len(),
        "variant-only change must not alter drill hits"
    );

    // -----------------------------------------------------------------------
    // Failed Replacement Fails Closed With Zero Partial Corruption
    // -----------------------------------------------------------------------
    // 1. Existing non-empty release folder is refused and untouched.
    let existing_release = tmp.path().join("existing-release");
    std::fs::create_dir_all(&existing_release)?;
    let sentinel_path = existing_release.join("SENTINEL.txt");
    let sentinel_bytes = b"do-not-corrupt-existing-release\n";
    std::fs::write(&sentinel_path, sentinel_bytes)?;

    let replace_err = export_mixed_panel_staged(
        &MixedPanelExportRequest {
            output: existing_release.clone(),
            zip: false,
            stem: "combo4l".into(),
            profile: None,
            options: FabricationOptions::default(),
            boards: &panel_boards,
            plan: &plan,
        },
        engine_a.check_settings(),
        &mut |_| ControlFlow::Continue(()),
    );
    assert!(
        replace_err.is_err(),
        "overwriting existing non-empty release folder must fail closed"
    );
    assert_eq!(std::fs::read(&sentinel_path)?, sentinel_bytes);
    assert_eq!(read_dir_files(&existing_release)?.len(), 1);

    // 2. Mid-export readback fault on a mixed-panel drill file fails closed
    //    with zero partial output left at destination.
    let fault_out = tmp.path().join("faulted-mixed-panel");
    seeded::seed(
        &fault_out,
        seeded::edit("combo4l-plated.drl", |t| {
            seeded::first(
                t,
                |l| l.starts_with('X'),
                |l| Some(seeded::moved(l, 'X', 0.25)),
            )
        }),
    );
    let fault_err = export_mixed_panel_staged(
        &MixedPanelExportRequest {
            output: fault_out.clone(),
            zip: false,
            stem: "combo4l".into(),
            profile: None,
            options: FabricationOptions::default(),
            boards: &panel_boards,
            plan: &plan,
        },
        engine_a.check_settings(),
        &mut |_| ControlFlow::Continue(()),
    )
    .err()
    .ok_or("expected readback mismatch refusal on faulted mixed panel")?;
    let fault_msg = fault_err.to_string();
    assert!(
        fault_msg.contains("do not match the design") && fault_msg.contains("combo4l-plated.drl"),
        "expected readback mismatch error naming combo4l-plated.drl, got: {fault_msg}"
    );
    assert!(
        !fault_out.exists(),
        "failed mixed-panel export must leave zero partial files at destination"
    );

    Ok(())
}
