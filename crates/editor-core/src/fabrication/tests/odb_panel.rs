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
    let odb_err = fabrication::generate(&snapshot, &with_odb, engine.check_settings())
        .err()
        .ok_or("expected ODB++ refusal in v0.3.5")?;
    assert!(
        odb_err.to_string().contains("ODB++")
            && odb_err.to_string().contains("temporarily disabled"),
        "unexpected ODB++ error: {odb_err}"
    );

    // Internal ODB++ emitter determinism and readback remain covered directly.
    let stem = fabrication::base_name(snapshot.project(), &with_odb)?;
    let odb_1 =
        fabrication::odb::archive_file(snapshot.project(), &legacy.identity, &with_odb, &stem)?;
    assert!(odb_1.name.ends_with("-odb.tgz"));
    let odb_2 =
        fabrication::odb::archive_file(snapshot.project(), &legacy.identity, &with_odb, &stem)?;
    assert_eq!(odb_1.bytes, odb_2.bytes);

    let mut pairs: Vec<(String, Vec<u8>)> = legacy
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    pairs.push((odb_1.name, odb_1.bytes));
    let found = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &with_odb,
            identity: &legacy.identity,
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
    let opts = FabricationOptions::default();
    let set = fabrication::generate(&snapshot, &opts, engine.check_settings())?;

    // Public ODB++ export is refused cleanly in v0.3.5.
    let odb_opts = FabricationOptions {
        outputs: Outputs {
            odb: true,
            ..Outputs::default()
        },
        ..FabricationOptions::default()
    };
    assert!(fabrication::generate(&snapshot, &odb_opts, engine.check_settings()).is_err());

    // Must contain `{stem}-vscore.gbr`.
    assert!(set.files.iter().any(|f| f.name.ends_with("-vscore.gbr")));

    // Inspect internal ODB++ Step-and-Repeat emitter directly.
    let stem = fabrication::base_name(snapshot.project(), &odb_opts)?;
    let odb_file =
        fabrication::odb::archive_file(snapshot.project(), &set.identity, &odb_opts, &stem)?;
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
    let mut pairs: Vec<(String, Vec<u8>)> = set
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    pairs.push((odb_file.name.clone(), odb_file.bytes.clone()));
    let mismatches = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &odb_opts,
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

/// D4 regression: colliding sanitized net tokens (`BUS[0]` and `BUS_0_`) MUST
/// remain bijective distinct EDA NET records with disjoint FID groups and
/// distinct `TOP` pad indices, while unconnected pads MUST reference `$NONE$`
/// at index 0 without aliasing real net 1.
#[test]
fn odb_bijective_nets_and_unconnected_none_sentinel() -> Fallible<()> {
    let engine = Engine::demo()?;
    let mut project = engine.project().clone();
    assert!(
        project.nets.len() >= 2,
        "demo project must have at least 2 nets"
    );
    // Rename two distinct nets so both sanitize to `BUS_0_`.
    let bus_bracket_id = project.nets[0].id;
    let bus_underscore_id = project.nets[1].id;
    project.nets[0].name = "BUS[0]".into();
    project.nets[1].name = "BUS_0_".into();

    // Ensure at least one component pad is unconnected (`pad.net == None`)
    // by disconnecting one terminal of a placed component.
    let placed_before = crate::layout::placed_pads(&project);
    let has_unconnected_already = placed_before.iter().any(|p| p.net.is_none());
    if !has_unconnected_already {
        // Remove the last net connection of the last net (or remove one connection from a net
        // that has >= 1 connection and isn't one of our two renamed nets, or pop one pad connection).
        let target_net = project
            .nets
            .iter_mut()
            .rev()
            .find(|n| !n.terminals.is_empty());
        if let Some(net) = target_net {
            net.terminals.pop();
        }
    }
    let placed_after = crate::layout::placed_pads(&project);
    assert!(
        placed_after.iter().any(|p| p.net.is_none()),
        "test fixture requires at least one unconnected component pad"
    );

    let snapshot = ProductionSnapshot::resolve(&project, None)?;
    let opts = FabricationOptions {
        outputs: Outputs {
            gerber: false,
            drill: false,
            assembly: false,
            drawings: false,
            odb: true,
            ipc2581: false,
        },
        ..FabricationOptions::default()
    };
    // Public export refuses ODB++ in v0.3.5; internal emitter remains covered directly.
    assert!(fabrication::generate(&snapshot, &opts, engine.check_settings()).is_err());
    let identity = fabrication::Identity {
        name: snapshot.project().name.clone(),
        ..fabrication::Identity::default()
    };
    let stem = fabrication::base_name(snapshot.project(), &opts)?;
    let odb_file = fabrication::odb::archive_file(snapshot.project(), &identity, &opts, &stem)?;
    let archive = odb::parse_tgz(&odb_file.bytes)?;
    let pcb = archive.steps.get("pcb").ok_or("missing pcb step")?;
    let eda = pcb.eda.as_ref().ok_or("missing eda/data")?;

    // 1. Index 0 must be `$NONE$` with 0 copper FIDs; total nets = 1 + project.nets.len().
    assert_eq!(eda.nets[0].name, fabrication::odb::UNCONNECTED_NET_NAME);
    assert!(eda.nets[0].feature_refs.is_empty());
    assert_eq!(eda.nets.len(), 1 + project.nets.len());

    // 2. `BUS[0]` and `BUS_0_` must have two distinct NET tokens and indices >= 1.
    let net1 = &eda.nets[1];
    let net2 = &eda.nets[2];
    assert_ne!(net1.name, net2.name, "colliding nets must not merge");
    assert!(
        net1.name.starts_with("BUS_0_"),
        "expected BUS_0_* token, got {}",
        net1.name
    );
    assert!(
        net2.name.starts_with("BUS_0_"),
        "expected BUS_0_* token, got {}",
        net2.name
    );
    let unique_names: std::collections::BTreeSet<&str> =
        eda.nets.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(
        unique_names.len(),
        eda.nets.len(),
        "all EDA net tokens must be pairwise distinct"
    );

    // 3. Disjoint FID groups for BUS[0] vs BUS_0_.
    let fids1: std::collections::BTreeSet<_> = net1.feature_refs.iter().copied().collect();
    let fids2: std::collections::BTreeSet<_> = net2.feature_refs.iter().copied().collect();
    assert!(
        !fids1.is_empty() && !fids2.is_empty(),
        "both renamed demo nets should carry copper feature refs"
    );
    assert!(
        fids1.is_disjoint(&fids2),
        "FID sets of BUS[0] and BUS_0_ must be disjoint"
    );

    // 4. Component TOP pad indices: BUS[0] -> 1, BUS_0_ -> 2, unconnected -> 0.
    let all_pins: Vec<_> = pcb
        .components_top
        .iter()
        .chain(&pcb.components_bot)
        .flat_map(|c| c.pins.iter())
        .collect();
    let has_bus_bracket_pad = placed_after.iter().any(|p| p.net == Some(bus_bracket_id));
    let has_bus_under_pad = placed_after
        .iter()
        .any(|p| p.net == Some(bus_underscore_id));
    if has_bus_bracket_pad {
        assert!(
            all_pins.iter().any(|p| p.net_num == 1),
            "expected TOP pad on net_num 1 (BUS[0])"
        );
    }
    if has_bus_under_pad {
        assert!(
            all_pins.iter().any(|p| p.net_num == 2),
            "expected TOP pad on net_num 2 (BUS_0_)"
        );
    }
    assert!(
        all_pins.iter().any(|p| p.net_num == 0),
        "expected unconnected TOP pad on net_num 0 ($NONE$)"
    );

    // 5. Full readback passes cleanly on the valid archive.
    let pairs = vec![(odb_file.name.clone(), odb_file.bytes.clone())];
    let found = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &identity,
            drawing: None,
        },
        &pairs,
        &mut |_| true,
    )?;
    assert!(found.is_empty(), "expected clean ODB++ readback: {found:?}");

    // 6. Negative readback check: corrupting the unconnected TOP pad net_num
    //    from 0 to 1 MUST be refused by readback.
    let mut tree = odb::unpack_tgz(&odb_file.bytes)?;
    let mut mutated_pin = false;
    for (path, data) in &mut tree {
        if path.ends_with("/layers/comp_+_top/components")
            || path.ends_with("/layers/comp_+_bot/components")
        {
            let text = String::from_utf8(data.clone())?;
            if text.contains(" 0 0 ") {
                let replaced = text.replacen(" 0 0 ", " 1 0 ", 1);
                *data = replaced.into_bytes();
                mutated_pin = true;
                break;
            }
        }
    }
    assert!(mutated_pin, "expected to mutate an unconnected TOP pin");
    let bad_bytes = odb::pack_tgz(&tree)?;
    let bad_pairs = vec![(odb_file.name.clone(), bad_bytes)];
    let bad_found = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &identity,
            drawing: None,
        },
        &bad_pairs,
        &mut |_| true,
    )?;
    assert!(
        !bad_found.is_empty(),
        "readback MUST refuse unconnected TOP pad aliased to net_num 1"
    );
    Ok(())
}

#[test]
fn odb_export_is_refused_in_v035() -> Fallible<()> {
    let engine = Engine::demo()?;
    let snapshot = ProductionSnapshot::resolve(engine.project(), None)?;
    let mut opts = FabricationOptions::default();
    opts.outputs.odb = true;
    let err = fabrication::generate(&snapshot, &opts, engine.check_settings())
        .err()
        .ok_or("expected ODB++ export refusal")?;
    let msg = err.to_string();
    assert!(
        msg.contains("ODB++") && msg.contains("temporarily disabled"),
        "unexpected ODB++ error: {msg}"
    );
    Ok(())
}
