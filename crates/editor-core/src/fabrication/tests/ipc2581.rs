//! IPC-2581 Rev B XML manufacturing export, determinism, escaping, and
//! `fabcheck::ipc2581` readback verification tests.
use super::Fallible;
use crate::Engine;
use crate::fabrication::{
    self, FabricationOptions, FileGroup, Outputs, ProductionSnapshot, readback,
};
use sparksmith_fabcheck::ipc2581 as reader;

#[test]
fn outputs_ipc2581_defaults_to_false_and_preserves_legacy_set() -> Fallible<()> {
    let opts = FabricationOptions::default();
    assert!(
        !opts.outputs.ipc2581,
        "Outputs.ipc2581 must default to false"
    );

    let engine = Engine::demo()?;
    let snapshot = ProductionSnapshot::resolve(engine.project(), None)?;
    let legacy = fabrication::generate(&snapshot, &opts, engine.check_settings())?;
    assert!(
        !legacy.files.iter().any(|f| f.group == FileGroup::Ipc2581),
        "legacy set must not contain IPC-2581 file"
    );

    let mut with_ipc = opts;
    with_ipc.outputs.ipc2581 = true;
    let set = fabrication::generate(&snapshot, &with_ipc, engine.check_settings())?;
    let ipc_files: Vec<_> = set
        .files
        .iter()
        .filter(|f| f.group == FileGroup::Ipc2581)
        .collect();
    assert_eq!(ipc_files.len(), 1);
    assert!(ipc_files[0].name.ends_with("-ipc2581.xml"));

    // Byte-for-byte determinism when creation_date is None (--date none).
    let set_2 = fabrication::generate(&snapshot, &with_ipc, engine.check_settings())?;
    let ipc_2 = set_2
        .files
        .iter()
        .find(|f| f.group == FileGroup::Ipc2581)
        .ok_or("missing second ipc2581 file")?;
    assert_eq!(ipc_files[0].bytes, ipc_2.bytes);

    // Mandatory readback parity must pass with zero mismatches.
    let pairs: Vec<(String, Vec<u8>)> = set
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();
    let found = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &with_ipc,
            identity: &set.identity,
            drawing: None,
        },
        &pairs,
        &mut |_| true,
    )?;
    assert!(found.is_empty(), "IPC-2581 readback mismatches: {found:?}");

    // Structural sanity checks via independent parser.
    let xml = std::str::from_utf8(&ipc_files[0].bytes)?;
    let doc = reader::parse(xml)?;
    assert_eq!(doc.revision, "B");
    assert_eq!(doc.units, "MILLIMETER");
    assert_eq!(doc.history.origination, "1970-01-01T00:00:00Z");
    assert!(doc.stackup.is_some());
    assert!(!doc.bom.is_empty());
    let pcb = doc.steps.get("pcb").ok_or("missing pcb step")?;
    assert!(!pcb.components.is_empty());
    assert!(!pcb.logical_nets.is_empty());
    assert!(!pcb.profile_outer.is_empty());
    Ok(())
}

#[test]
fn ipc2581_readback_detects_tampered_component_position() -> Fallible<()> {
    let engine = Engine::demo()?;
    let snapshot = ProductionSnapshot::resolve(engine.project(), None)?;
    let opts = FabricationOptions {
        outputs: Outputs {
            gerber: false,
            drill: false,
            assembly: false,
            drawings: false,
            odb: false,
            ipc2581: true,
        },
        ..FabricationOptions::default()
    };
    let set = fabrication::generate(&snapshot, &opts, engine.check_settings())?;
    let mut pairs: Vec<(String, Vec<u8>)> = set
        .files
        .iter()
        .map(|f| (f.name.clone(), f.bytes.clone()))
        .collect();

    // Corrupt a component location in the XML.
    for (name, bytes) in &mut pairs {
        if name.ends_with("-ipc2581.xml") {
            let xml = String::from_utf8(bytes.clone())?;
            let tampered = xml.replacen("<Location x=\"", "<Location x=\"999", 1);
            *bytes = tampered.into_bytes();
        }
    }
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
    assert!(
        !found.is_empty(),
        "tampered IPC-2581 component must be rejected by readback"
    );
    Ok(())
}

#[test]
fn ipc2581_escapes_xml_special_characters() -> Fallible<()> {
    let mut project = Engine::demo()?.project().clone();
    project.name = "Sensor <Rev 1> & \"Test\" 'Board'".into();
    let snapshot = ProductionSnapshot::resolve(&project, None)?;
    let opts = FabricationOptions {
        creation_date: Some("2026-12-13T18:00:00Z".into()),
        outputs: Outputs {
            gerber: false,
            drill: false,
            assembly: false,
            drawings: false,
            odb: false,
            ipc2581: true,
        },
        ..FabricationOptions::default()
    };
    let set = fabrication::generate(&snapshot, &opts, &Default::default())?;
    let xml_file = set
        .files
        .iter()
        .find(|f| f.group == FileGroup::Ipc2581)
        .ok_or("missing ipc2581")?;
    let xml = std::str::from_utf8(&xml_file.bytes)?;
    let doc = reader::parse(xml)?;
    assert_eq!(doc.history.origination, "2026-12-13T18:00:00Z");
    assert!(doc.history.comment.contains(&project.name));
    Ok(())
}

/// Build an independent 4-layer board fixture containing a through via (L1-L4,
/// top-tented / bottom-open), an L1-L2 blind via (untented -> top-open only),
/// and an L2-L3 buried via (untented -> neither mask opens).
fn four_layer_via_span_fixture() -> Fallible<crate::model::Project> {
    use crate::model::{CopperLayer, Stackup, Via, ViaFill, ViaSpan, ViaTenting};
    use crate::units::{Nm, PointNm};

    let mut project = Engine::demo()?.project().clone();
    project.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
    project.stackup = Stackup::preset(4)?;
    project.vias.clear();
    project.fills.clear();
    project.tracks.clear();
    // Move existing parts into the upper half so via coordinates at y=10 mm
    // are completely isolated from component pads.
    for (idx, p) in project.placements.iter_mut().enumerate() {
        p.position = PointNm::from_mm_f64_rounded([10.0 + (idx as f64) * 8.0, 22.0])?;
    }
    let net = project
        .nets
        .first()
        .ok_or("fixture requires at least one net")?
        .id;

    let mut next_id = project.next_id;
    let mut push_via =
        |at: [f64; 2], drill: f64, dia: f64, span: ViaSpan, tenting: ViaTenting| -> Fallible<()> {
            let id = next_id;
            next_id += 1;
            project.vias.push(Via {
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

    // 1. Through via (L1-L4): tented on Top, open on Bottom.
    push_via(
        [10.0, 10.0],
        0.300,
        0.600,
        ViaSpan::Through,
        ViaTenting::Top,
    )?;
    // 2. Blind via (L1-L2): untented -> open on Top ONLY, pads on L1 & L2 ONLY.
    push_via(
        [15.0, 10.0],
        0.200,
        0.450,
        ViaSpan::Blind {
            start_layer: CopperLayer::Top,
            end_layer: CopperLayer::Inner(1),
        },
        ViaTenting::None,
    )?;
    // 3. Buried via (L2-L3): untented -> NO mask opening on either side, pads on L2 & L3 ONLY.
    push_via(
        [20.0, 10.0],
        0.250,
        0.500,
        ViaSpan::Buried {
            start_layer: CopperLayer::Inner(1),
            end_layer: CopperLayer::Inner(2),
        },
        ViaTenting::None,
    )?;
    project.next_id = next_id;
    Ok(project)
}

#[test]
fn ipc2581_four_layer_preserves_via_spans_and_readback_rejects_stray_pad_on_l4() -> Fallible<()> {
    let project = four_layer_via_span_fixture()?;
    let snapshot = ProductionSnapshot::resolve(&project, None)?;
    let opts = FabricationOptions {
        outputs: Outputs {
            gerber: false,
            drill: false,
            assembly: false,
            drawings: false,
            odb: false,
            ipc2581: true,
        },
        ..FabricationOptions::default()
    };
    let set = fabrication::generate(&snapshot, &opts, &Default::default())?;
    let xml_file = set
        .files
        .iter()
        .find(|f| f.group == FileGroup::Ipc2581)
        .ok_or("missing ipc2581 file")?;
    let xml = std::str::from_utf8(&xml_file.bytes)?;
    let doc = reader::parse(xml)?;
    let pcb = doc.steps.get("pcb").ok_or("missing pcb step")?;

    let has_point = |pts: &[[f64; 2]], target: [f64; 2]| {
        pts.iter()
            .any(|p| (p[0] - target[0]).hypot(p[1] - target[1]) < 0.002)
    };
    let via_pad_points = |layer: &str| -> Fallible<Vec<[f64; 2]>> {
        let feats = pcb
            .layer_features
            .get(layer)
            .ok_or_else(|| format!("missing layer {layer}"))?;
        Ok(feats
            .pads
            .iter()
            .filter(|p| p.pad_usage == "VIA")
            .map(|p| p.at)
            .collect())
    };

    // 1. Copper via pads ONLY on spanned layers:
    let l1 = via_pad_points("L1_TOP")?;
    let l2 = via_pad_points("L2_INNER1")?;
    let l3 = via_pad_points("L3_INNER2")?;
    let l4 = via_pad_points("L4_BOTTOM")?;
    // L1: through + blind (NO buried)
    assert!(has_point(&l1, [10.0, 10.0]));
    assert!(has_point(&l1, [15.0, 10.0]));
    assert!(
        !has_point(&l1, [20.0, 10.0]),
        "buried via must not appear on L1"
    );
    // L2: through + blind + buried
    assert!(has_point(&l2, [10.0, 10.0]));
    assert!(has_point(&l2, [15.0, 10.0]));
    assert!(has_point(&l2, [20.0, 10.0]));
    // L3: through + buried (NO blind)
    assert!(has_point(&l3, [10.0, 10.0]));
    assert!(
        !has_point(&l3, [15.0, 10.0]),
        "L1-L2 blind via must not appear on L3"
    );
    assert!(has_point(&l3, [20.0, 10.0]));
    // L4: through ONLY (NO blind, NO buried)
    assert!(has_point(&l4, [10.0, 10.0]));
    assert!(
        !has_point(&l4, [15.0, 10.0]),
        "L1-L2 blind via must not appear on L4"
    );
    assert!(
        !has_point(&l4, [20.0, 10.0]),
        "L2-L3 buried via must not appear on L4"
    );

    // 2. Solder mask openings:
    let top_mask_pts: Vec<[f64; 2]> = pcb
        .layer_features
        .get("TOP_MASK")
        .ok_or("missing TOP_MASK")?
        .pads
        .iter()
        .map(|p| p.at)
        .collect();
    let bot_mask_pts: Vec<[f64; 2]> = pcb
        .layer_features
        .get("BOT_MASK")
        .ok_or("missing BOT_MASK")?
        .pads
        .iter()
        .map(|p| p.at)
        .collect();
    assert!(
        !has_point(&top_mask_pts, [10.0, 10.0]),
        "top-tented through via must not open TOP_MASK"
    );
    assert!(
        has_point(&top_mask_pts, [15.0, 10.0]),
        "untented L1-L2 blind via must open TOP_MASK"
    );
    assert!(
        !has_point(&top_mask_pts, [20.0, 10.0]),
        "buried L2-L3 via must never open TOP_MASK"
    );
    assert!(
        has_point(&bot_mask_pts, [10.0, 10.0]),
        "through via with ViaTenting::Top must open BOT_MASK"
    );
    assert!(
        !has_point(&bot_mask_pts, [15.0, 10.0]),
        "L1-L2 blind via must never open BOT_MASK"
    );
    assert!(
        !has_point(&bot_mask_pts, [20.0, 10.0]),
        "buried L2-L3 via must never open BOT_MASK"
    );

    // 3. Separate per-span drill <Layer> declarations and <LayerFeature> groups:
    let drill_span_of = |name: &str| {
        doc.layers
            .iter()
            .find(|l| l.name == name && l.layer_function == "DRILL")
            .and_then(|l| l.span.as_deref())
    };
    assert_eq!(drill_span_of("DRILL_PTH"), Some("L1_TOP:L4_BOTTOM"));
    assert_eq!(drill_span_of("DRILL_L1_L2_BLIND"), Some("L1_TOP:L2_INNER1"));
    assert_eq!(
        drill_span_of("DRILL_L2_L3_BURIED"),
        Some("L2_INNER1:L3_INNER2")
    );

    let drill_pts = |layer: &str| -> Fallible<Vec<[f64; 2]>> {
        let feats = pcb
            .layer_features
            .get(layer)
            .ok_or_else(|| format!("missing drill layer {layer}"))?;
        Ok(feats.holes.iter().map(|h| h.at).collect())
    };
    let pth_pts = drill_pts("DRILL_PTH")?;
    let blind_pts = drill_pts("DRILL_L1_L2_BLIND")?;
    let buried_pts = drill_pts("DRILL_L2_L3_BURIED")?;
    assert!(has_point(&pth_pts, [10.0, 10.0]));
    assert!(!has_point(&pth_pts, [15.0, 10.0]));
    assert!(!has_point(&pth_pts, [20.0, 10.0]));
    assert_eq!(blind_pts.len(), 1);
    assert!(has_point(&blind_pts, [15.0, 10.0]));
    assert_eq!(buried_pts.len(), 1);
    assert!(has_point(&buried_pts, [20.0, 10.0]));

    // 4. Clean readback passes with zero mismatches.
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
    assert!(found.is_empty(), "expected clean readback, got: {found:?}");

    // 5. Negative mutation #1: add a stray copper pad for the L1-L2 blind via on L4_BOTTOM.
    let l4_marker = "<LayerFeature layerRef=\"L4_BOTTOM\">\n";
    let stray_pad = concat!(
        "<LayerFeature layerRef=\"L4_BOTTOM\">\n",
        "          <Set polarity=\"POSITIVE\">\n",
        "            <Pad padstackDefRef=\"VIA\" padUsage=\"VIA\">\n",
        "              <Location x=\"15.000000\" y=\"10.000000\"/>\n",
        "              <Circle diameter=\"0.450000\"/>\n",
        "            </Pad>\n",
        "          </Set>\n",
    );
    assert!(xml.contains(l4_marker));
    let mutated_l4_pad = xml.replacen(l4_marker, stray_pad, 1);
    let mutated_pairs = vec![(xml_file.name.clone(), mutated_l4_pad.into_bytes())];
    let bad_l4 = readback::check(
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
        bad_l4.iter().any(|m| m.file.contains("L4_BOTTOM")),
        "readback MUST reject stray blind-via pad on L4_BOTTOM, got: {bad_l4:?}"
    );

    // 6. Negative mutation #2: add a stray bottom solder mask opening for the L1-L2 blind via.
    let bot_mask_marker =
        "<LayerFeature layerRef=\"BOT_MASK\">\n          <Set polarity=\"POSITIVE\">\n";
    let stray_mask = concat!(
        "<LayerFeature layerRef=\"BOT_MASK\">\n",
        "          <Set polarity=\"POSITIVE\">\n",
        "            <Pad padstackDefRef=\"MASK_VIA\">\n",
        "              <Location x=\"15.000000\" y=\"10.000000\"/>\n",
        "              <Circle diameter=\"0.550000\"/>\n",
        "            </Pad>\n",
    );
    assert!(xml.contains(bot_mask_marker));
    let mutated_mask = xml.replacen(bot_mask_marker, stray_mask, 1);
    let mutated_mask_pairs = vec![(xml_file.name.clone(), mutated_mask.into_bytes())];
    let bad_mask = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &set.identity,
            drawing: None,
        },
        &mutated_mask_pairs,
        &mut |_| true,
    )?;
    assert!(
        bad_mask.iter().any(|m| m.file.contains("BOT_MASK")),
        "readback MUST reject stray blind-via opening on BOT_MASK, got: {bad_mask:?}"
    );

    // 7. Negative mutation #3: corrupt drill span endpoints of DRILL_L1_L2_BLIND to full-stack.
    let mutated_span = xml.replacen(
        "name=\"DRILL_L1_L2_BLIND\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\" span=\"L1_TOP:L2_INNER1\"",
        "name=\"DRILL_L1_L2_BLIND\" layerFunction=\"DRILL\" side=\"ALL\" polarity=\"POSITIVE\" span=\"L1_TOP:L4_BOTTOM\"",
        1,
    );
    assert_ne!(mutated_span, xml);
    let mutated_span_pairs = vec![(xml_file.name.clone(), mutated_span.into_bytes())];
    let bad_span = readback::check(
        &readback::Set {
            snapshot: &snapshot,
            options: &opts,
            identity: &set.identity,
            drawing: None,
        },
        &mutated_span_pairs,
        &mut |_| true,
    )?;
    assert!(
        bad_span
            .iter()
            .any(|m| m.file.contains("DRILL_L1_L2_BLIND")),
        "readback MUST reject wrong drill span endpoints, got: {bad_span:?}"
    );

    Ok(())
}
