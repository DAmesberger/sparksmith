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
