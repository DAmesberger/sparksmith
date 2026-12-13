//! Multi-variant production archive planner tests: slug deduplication,
//! fitted/DNP/substitution delta calculation, and deterministic package output.
use super::Fallible;
use crate::fabrication::variants_archive::{self, VariantDeltaKind};
use crate::fabrication::{FabricationOptions, Identity, ProductionSnapshot};
use crate::instances::variants::VariantCommand;
use crate::model::Population;
use crate::{Engine, Operation, Outcome};
use std::collections::BTreeSet;

#[test]
fn variant_slug_normalizes_and_deduplicates() {
    let mut used = BTreeSet::new();
    assert_eq!(
        variants_archive::variant_slug("Default", &mut used),
        "default"
    );
    assert_eq!(
        variants_archive::variant_slug("Pro / PoE + Wi-Fi", &mut used),
        "pro-poe-wi-fi"
    );
    assert_eq!(
        variants_archive::variant_slug("Pro (PoE / Wi-Fi)", &mut used),
        "pro-poe-wi-fi-2"
    );
    assert_eq!(variants_archive::variant_slug("   ", &mut used), "variant");
}

#[test]
fn build_variant_packages_emits_default_and_named_variants_with_deltas() -> Fallible<()> {
    let mut engine = Engine::demo()?;
    let r1 = engine
        .project()
        .instance_by_designator("R1")
        .ok_or("R1")?
        .id;
    let lite_id = match engine.apply(
        engine.revision(),
        Operation::Variant(VariantCommand::Add {
            name: "Lite Build".into(),
            copy_of: None,
        }),
    )? {
        Outcome::VariantAdded { variant } => variant,
        other => return Err(format!("unexpected outcome: {other:?}").into()),
    };
    engine.apply(
        engine.revision(),
        Operation::Variant(VariantCommand::SetPopulation {
            instances: vec![r1],
            variant: Some(lite_id),
            population: Some(Population::NotPopulated),
        }),
    )?;

    let snapshot = ProductionSnapshot::resolve(engine.project(), None)?;
    let identity = Identity {
        name: engine.project().name.clone(),
        guid: "00000000-0000-4000-8000-000000000001".into(),
        revision: "abcdef0123456789".into(),
    };
    let pkgs = variants_archive::build_variant_packages(
        &snapshot,
        &identity,
        &FabricationOptions::default(),
        engine.check_settings(),
        "demo",
    )?;
    assert_eq!(pkgs.len(), 2);
    assert_eq!(pkgs[0].summary.slug, "default");
    assert!(pkgs[0].summary.is_default);
    assert!(pkgs[0].summary.deltas.is_empty());

    assert_eq!(pkgs[1].summary.slug, "lite-build");
    assert!(!pkgs[1].summary.is_default);
    assert_eq!(pkgs[1].summary.dnp_count, pkgs[0].summary.dnp_count + 1);
    assert_eq!(
        pkgs[1].summary.fitted_count + 1,
        pkgs[0].summary.fitted_count
    );
    assert_eq!(pkgs[1].summary.deltas.len(), 1);
    assert_eq!(pkgs[1].summary.deltas[0].designator, "R1");
    assert_eq!(
        pkgs[1].summary.deltas[0].kind,
        VariantDeltaKind::NotPopulated
    );
    assert!(
        pkgs[1]
            .files
            .iter()
            .any(|f| f.name == "variants/lite-build/demo-bom.csv")
    );
    assert!(
        pkgs[1]
            .files
            .iter()
            .any(|f| f.name == "variants/lite-build/manifest.json")
    );
    Ok(())
}
