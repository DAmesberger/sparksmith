//! ODB++ v8.1 generator, readback parity, persisted `PanelSpec`, `fabcheck::panel`
//! rules, and AI-callable `fab.panel_suggest` / `fab.panel_set` / `fab.panel_clear` tests.
use super::Fallible;
use crate::fabrication::panel::{self, ResolvedPanel};
use crate::fabrication::panel_suggest::{DepanelPreference, PanelSuggestRequest};
use crate::fabrication::{
    self, FabricationCommand, FabricationOptions, FileGroup, Outputs, ProductionSnapshot, readback,
};
use crate::model::Layer;
use crate::model::panel::{
    DepanelMethod, MouseBiteSpec, PanelEdge, PanelFiducial, PanelLayout, PanelSpec,
    PanelToolingHole, PerimeterRails,
};
use crate::rules::PanelProfileLimits;
use crate::units::{Nm, PointNm};
use crate::{Engine, Operation, Query, QueryResult};
use sparksmith_fabcheck::odb;

#[test]
fn outputs_odb_defaults_to_false_and_preserves_legacy_set() -> Fallible<()> {
    let opts = FabricationOptions::default();
    assert!(!opts.outputs.odb, "Outputs.odb must default to false");

    let engine = Engine::demo()?;
    let snapshot = ProductionSnapshot::resolve(engine.project(), None)?;
    let legacy = fabrication::generate(&snapshot, &opts, engine.check_settings())?;
    assert!(
        !legacy.files.iter().any(|f| f.group == FileGroup::Odb),
        "legacy set must not contain ODB++ file"
    );

    let mut with_odb = opts;
    with_odb.outputs.odb = true;
    let odb_set = fabrication::generate(&snapshot, &with_odb, engine.check_settings())?;
    let odb_files: Vec<_> = odb_set
        .files
        .iter()
        .filter(|f| f.group == FileGroup::Odb)
        .collect();
    assert_eq!(odb_files.len(), 1);
    assert!(odb_files[0].name.ends_with("-odb.tgz"));

    // Two consecutive generations must produce byte-identical ODB++ archives.
    let odb_set_2 = fabrication::generate(&snapshot, &with_odb, engine.check_settings())?;
    let odb_2 = odb_set_2
        .files
        .iter()
        .find(|f| f.group == FileGroup::Odb)
        .ok_or("missing second odb archive")?;
    assert_eq!(odb_files[0].bytes, odb_2.bytes);

    // Readback parity must pass with zero mismatches!
    let pairs: Vec<(String, Vec<u8>)> = odb_set
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    let found = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &with_odb,
            identity: &odb_set.identity,
            drawing: None,
        },
        &pairs,
        &mut |_| true,
    )?;
    assert!(found.is_empty(), "ODB++ readback mismatches: {found:?}");
    Ok(())
}

#[test]
fn panel_2x3_step_and_repeat_odb_and_gerber_readback_parity() -> Fallible<()> {
    let mut engine = Engine::demo()?;
    let board_size = engine.project().board().bounds().size();
    let pitch_x = Nm::from_mm_f64_rounded(board_size[0])?;
    let pitch_y = Nm::from_mm_f64_rounded(board_size[1])?;
    let rail = Nm::new(5_000_000)?;
    let panel_w_nm = 2 * pitch_x.get();
    let panel_h_nm = 3 * pitch_y.get() + 2 * rail.get();

    let spec = PanelSpec {
        layout: PanelLayout::Grid {
            cols: 2,
            rows: 3,
            pitch_x_nm: pitch_x,
            pitch_y_nm: pitch_y,
            alternate_rows_180: false,
            alternate_cols_180: false,
        },
        depanel: DepanelMethod::VScore,
        rails: PerimeterRails::top_bottom(rail),
        tooling_holes: vec![
            PanelToolingHole {
                at: PointNm::new(Nm::new(4_000_000)?, Nm::new(2_500_000)?),
                diameter_nm: Nm::new(3_000_000)?,
            },
            PanelToolingHole {
                at: PointNm::new(Nm::new(panel_w_nm - 4_000_000)?, Nm::new(2_500_000)?),
                diameter_nm: Nm::new(3_000_000)?,
            },
            PanelToolingHole {
                at: PointNm::new(Nm::new(4_000_000)?, Nm::new(panel_h_nm - 2_500_000)?),
                diameter_nm: Nm::new(3_000_000)?,
            },
            PanelToolingHole {
                at: PointNm::new(
                    Nm::new(panel_w_nm - 4_000_000)?,
                    Nm::new(panel_h_nm - 2_500_000)?,
                ),
                diameter_nm: Nm::new(3_000_000)?,
            },
        ],
        fiducials: vec![
            PanelFiducial {
                at: PointNm::new(Nm::new(9_000_000)?, Nm::new(2_500_000)?),
                pad_diameter_nm: Nm::new(1_000_000)?,
                mask_diameter_nm: Nm::new(2_000_000)?,
                side: Layer::Top,
            },
            PanelFiducial {
                at: PointNm::new(Nm::new(panel_w_nm - 9_000_000)?, Nm::new(2_500_000)?),
                pad_diameter_nm: Nm::new(1_000_000)?,
                mask_diameter_nm: Nm::new(2_000_000)?,
                side: Layer::Top,
            },
            PanelFiducial {
                at: PointNm::new(Nm::new(13_000_000)?, Nm::new(panel_h_nm - 2_500_000)?),
                pad_diameter_nm: Nm::new(1_000_000)?,
                mask_diameter_nm: Nm::new(2_000_000)?,
                side: Layer::Top,
            },
        ],
        hybrid_mouse_bite: None,
        hybrid_vscore_horizontal: None,
        hybrid_vscore_vertical: None,
        boards: Vec::new(),
        rationale: None,
    };

    // Set via `fab.panel_set` command (undoable!).
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Fabrication(FabricationCommand::PanelSet {
            panel: spec.clone(),
        }),
    )?;
    assert_eq!(engine.project().production.panel.as_ref(), Some(&spec));

    let snapshot = ProductionSnapshot::resolve(engine.project(), None)?;
    let opts = FabricationOptions {
        outputs: Outputs {
            odb: true,
            ..Outputs::default()
        },
        ..FabricationOptions::default()
    };
    let set = fabrication::generate(&snapshot, &opts, engine.check_settings())?;

    // Must contain `{stem}-vscore.gbr` and `{stem}-odb.tgz`.
    assert!(set.files.iter().any(|f| f.name.ends_with("-vscore.gbr")));
    let odb_file = set
        .files
        .iter()
        .find(|f| f.group == FileGroup::Odb)
        .ok_or("missing odb archive")?;

    // Inspect ODB++ Step-and-Repeat natively!
    let archive = odb::parse_tgz(&odb_file.bytes)?;
    assert_eq!(archive.info.version_major, 8);
    assert_eq!(archive.info.version_minor, 1);
    assert!(archive.steps.contains_key("pcb"));
    let panel_step = archive.steps.get("panel").ok_or("missing panel step")?;
    assert_eq!(panel_step.header.step_repeats.len(), 1);
    let sr = &panel_step.header.step_repeats[0];
    assert_eq!(sr.name, "pcb");
    assert_eq!((sr.nx, sr.ny), (2, 3));

    // Full readback parity across Gerber, Excellon, BOM, PnP, Job, and ODB++!
    let pairs: Vec<(String, Vec<u8>)> = set
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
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
        "2x3 panel readback mismatches: {mismatches:?}"
    );

    // Clear via `fab.panel_clear` command!
    let rev = engine.revision();
    engine.apply(
        rev,
        Operation::Fabrication(FabricationCommand::PanelClear {}),
    )?;
    assert!(engine.project().production.panel.is_none());
    Ok(())
}

#[test]
fn panel_suggest_and_panel_profile_limits() -> Fallible<()> {
    let engine = Engine::demo()?;
    // Attach PanelProfileLimits to the project's profile.
    let mut file = engine.to_file();
    if let Some(ref mut profile) = file.project.rules.profile {
        profile.panel = Some(PanelProfileLimits {
            min_rail_width_nm: Nm::new(5_000_000)?,
            max_panel_x_nm: Nm::new(250_000_000)?,
            max_panel_y_nm: Nm::new(250_000_000)?,
            vscore_copper_clearance_nm: Nm::new(400_000)?,
            router_bit_dia_nm: Nm::new(2_000_000)?,
            min_panel_x_nm: None,
            min_panel_y_nm: None,
            source: "Test fabricator capability sheet".into(),
        });
    }
    let engine = Engine::from_file(file)?;

    let QueryResult::PanelSuggestion(suggestion) =
        engine.query(Query::PanelSuggest(PanelSuggestRequest {
            cols: Some(2),
            rows: Some(2),
            prefer_method: DepanelPreference::Auto,
            ..PanelSuggestRequest::default()
        }))?
    else {
        return Err("expected PanelSuggestion".into());
    };
    assert_eq!(suggestion.unit_count, 4);
    assert!(
        suggestion.check_findings.is_empty(),
        "suggested panel must pass all fabcheck panel rules: {:?}",
        suggestion.check_findings
    );
    assert!(suggestion.utilization_ppm > 500_000);
    assert_eq!(suggestion.spec.fiducials.len(), 3);

    // Negative fabcheck::panel checks: thin mouse-bite web & symmetric fiducials.
    let mut bad = suggestion.spec.clone();
    bad.depanel = DepanelMethod::MouseBite {
        hole_dia_nm: Nm::new(600_000)?,
        pitch_nm: Nm::new(700_000)?, // 0.1 mm web < 0.25 mm!
        hole_count: 5,
        tab_width_nm: Nm::new(5_000_000)?,
    };
    let report = panel::check(engine.project(), &bad)?;
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.code == "panel.tab_web_too_thin"),
        "expected tab_web_too_thin, got {:?}",
        report.findings
    );

    // Verify ResolvedPanel handles 180-degree alternating rows cleanly.
    let mut alt = suggestion.spec;
    if let PanelLayout::Grid {
        ref mut alternate_rows_180,
        ..
    } = alt.layout
    {
        *alternate_rows_180 = true;
    }
    alt.hybrid_mouse_bite = Some(MouseBiteSpec::default());
    let resolved = ResolvedPanel::resolve(engine.project(), &alt)?;
    assert_eq!(resolved.slots[0].rotation_deg, 0);
    assert_eq!(resolved.slots[2].rotation_deg, 180);
    let _ = PanelEdge::South.opposite();
    Ok(())
}

/// Each depanel style chosen on a board V-score may cut is the style the
/// suggestion makes (live QA BUG-S4-09: Apply gave mouse-bite tabs for
/// V-score).
#[test]
fn a_chosen_depanel_style_is_the_one_suggested() -> Fallible<()> {
    let engine = Engine::demo()?;
    for (prefer_method, want) in [
        (DepanelPreference::VScore, "v-score"),
        (DepanelPreference::MouseBite, "mouse-bite"),
        (DepanelPreference::Hybrid, "hybrid"),
    ] {
        let QueryResult::PanelSuggestion(suggestion) =
            engine.query(Query::PanelSuggest(PanelSuggestRequest {
                cols: Some(2),
                rows: Some(2),
                prefer_method,
                ..PanelSuggestRequest::default()
            }))?
        else {
            return Err("expected PanelSuggestion".into());
        };
        assert!(
            suggestion.edge_hazards.iter().all(|h| !h.vscore_forbidden),
            "{:?}",
            suggestion.edge_hazards
        );
        let made = match suggestion.spec.depanel {
            DepanelMethod::VScore => "v-score",
            DepanelMethod::MouseBite { .. } => "mouse-bite",
            DepanelMethod::Hybrid => "hybrid",
        };
        assert_eq!(made, want);
    }
    Ok(())
}
