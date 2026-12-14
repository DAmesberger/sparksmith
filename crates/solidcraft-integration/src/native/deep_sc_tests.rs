//! Integration tests for SolidCraft v0.64.0 deep `.sc` integration:
//! 1. `.sc` extension default + legacy `.solidcraft` compatibility + `container.json` `generator`
//! 2. Official `plugins/sparksmith/{meta,interface}.json` slot (zero 30 KiB chunking) + legacy read fallback
//! 3. Per-component `metadata["io.sparksmith.component"]` BOM metadata
//! 4. Native `ConfigTable` assembly variants with deterministic FNV-1a row identities
//! 5. Asymmetric `ViaTenting::Top` / `ViaTenting::Bottom` visual handling

use crate::export::Format;
use crate::interface::{
    self, METADATA_KEY, PLUGIN_ID, PLUGIN_INTERFACE_KEY, PLUGIN_META_KEY, read_metadata,
    write_plugin_interface,
};
use crate::native::{
    COMPONENT_METADATA_KEY, DEFAULT_EXTENSION, LEGACY_EXTENSION, Native, files::test_file,
    validate_path,
};
use crate::project;
use crate::{Error, Result};
use serde_json::{Value, json};
use sparksmith_core::{AssemblyVariant, Engine, Population, VariantOverride, ViaTenting};
use std::collections::BTreeMap;

fn zip_contains_entry_name(path: &std::path::Path, entry_name: &str) -> Result<bool> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 4 || &bytes[0..4] != b"PK\x03\x04" {
        return Err(Error::Verification(
            "file is not a ZIP .sc container".into(),
        ));
    }
    let needle = entry_name.as_bytes();
    Ok(bytes.windows(needle.len()).any(|w| w == needle))
}

#[test]
fn sc_extension_default_legacy_read_and_container_generator_stamp() -> Result<()> {
    assert_eq!(DEFAULT_EXTENSION, "sc");
    assert_eq!(LEGACY_EXTENSION, "solidcraft");
    assert_eq!(Format::Solidcraft.extension(), "sc");

    validate_path("board.sc")?;
    validate_path("board.SC")?;
    validate_path("legacy.solidcraft")?;
    assert!(validate_path("board.step").is_err());

    let native = Native::new("Generator Check")?;
    let dir = tempfile::tempdir()?;
    let sc_path = dir.path().join("gen_check.sc");
    let sc_str = sc_path
        .to_str()
        .ok_or_else(|| Error::Invalid("non-UTF8 path".into()))?;
    native.save_new(test_file(sc_str))?;

    assert!(zip_contains_entry_name(&sc_path, "container.json")?);
    let reopened_sc = Native::open(sc_str)?;
    let generator = reopened_sc
        .session()
        .doc
        .container_generator
        .as_ref()
        .ok_or_else(|| Error::Verification("missing container_generator after reopen".into()))?;
    assert_eq!(generator["name"], "Sparksmith");
    assert_eq!(generator["version"], env!("CARGO_PKG_VERSION"));

    // Legacy .solidcraft filename still opens cleanly.
    let legacy_path = dir.path().join("legacy.solidcraft");
    let legacy_str = legacy_path
        .to_str()
        .ok_or_else(|| Error::Invalid("non-UTF8 path".into()))?;
    native.save_new(test_file(legacy_str))?;
    let reopened = Native::open(legacy_str)?;
    assert_eq!(reopened.evaluation_error(), None);
    Ok(())
}

#[test]
fn plugin_slot_stores_large_interface_unchunked_with_legacy_fallback() -> Result<()> {
    let _context = crate::looks::test_context().map(|c| c.enter());
    let engine = Engine::demo().map_err(|e| Error::Verification(e.to_string()))?;
    let sidecar = sparksmith_core::interface::publish::candidate(
        engine.project(),
        crate::export::Tier::Interface,
        sparksmith_core::ids::InterfaceSourceId(0x2a),
    )
    .map_err(|e| Error::Verification(e.to_string()))?;
    let exported = interface::build(engine.project(), sidecar)?;

    // Zero legacy chunked metadata keys written on new .sc exports.
    let doc_meta = &exported.native().session().doc.metadata.0;
    assert!(
        !doc_meta.contains_key(METADATA_KEY),
        "new exports must not write legacy chunked metadata key"
    );
    assert!(
        !doc_meta.contains_key(&format!("{METADATA_KEY}.0")),
        "new exports must not write legacy chunk 0"
    );

    let dir = tempfile::tempdir()?;
    let sc_path = dir.path().join("board_iface.sc");
    let sc_str = sc_path
        .to_str()
        .ok_or_else(|| Error::Invalid("non-UTF8 path".into()))?;
    exported.save_new(test_file(sc_str))?;

    // Verify raw .sc zip contains official plugins/sparksmith/{meta,interface}.json entries.
    assert!(zip_contains_entry_name(
        &sc_path,
        &format!("plugins/{PLUGIN_META_KEY}")
    )?);
    assert!(zip_contains_entry_name(
        &sc_path,
        &format!("plugins/{PLUGIN_INTERFACE_KEY}")
    )?);

    let reopened = Native::open(sc_str)?;
    let meta_bytes = reopened
        .plugin_file(PLUGIN_META_KEY)
        .ok_or_else(|| Error::Verification("missing plugins/sparksmith/meta.json".into()))?;
    let meta: Value =
        serde_json::from_slice(meta_bytes).map_err(|e| Error::Verification(e.to_string()))?;
    assert_eq!(meta["plugin"], PLUGIN_ID);
    assert_eq!(meta["name"], "Sparksmith");
    assert_eq!(meta["plugin_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(meta["format"], sparksmith_core::interface::FORMAT);
    assert!(reopened.plugin_file(PLUGIN_INTERFACE_KEY).is_some());
    assert_eq!(read_metadata(&reopened)?, Some(exported.sidecar.clone()));

    // Verify large (>40 KiB) unchunked payload round-trips cleanly via plugins/sparksmith/.
    let big_sidecar = exported.sidecar.clone();
    // Pad with a harmless whitespace/large comment-free sidecar text check via write_plugin_interface.
    let mut text = big_sidecar
        .text()
        .map_err(|e| Error::Verification(e.to_string()))?;
    text.push_str(&" ".repeat(40_000));
    assert!(text.len() > 40_000);
    let mut big_native = Native::new("Large Plugin Slot")?;
    write_plugin_interface(&mut big_native, &text)?;
    let big_path = dir.path().join("big_iface.sc");
    let big_str = big_path
        .to_str()
        .ok_or_else(|| Error::Invalid("non-UTF8 path".into()))?;
    big_native.save_new(test_file(big_str))?;
    let reopened_big = Native::open(big_str)?;
    assert_eq!(
        reopened_big
            .plugin_file(PLUGIN_INTERFACE_KEY)
            .map(<[u8]>::len),
        Some(text.len())
    );
    big_sidecar
        .check()
        .map_err(|e| Error::Verification(e.to_string()))?;
    assert_eq!(read_metadata(&reopened_big)?, Some(big_sidecar));

    // Verify legacy chunked metadata fallback still works when reading older .solidcraft files.
    let mut legacy = Native::new("Legacy Chunked")?;
    let small_text = exported
        .sidecar
        .text()
        .map_err(|e| Error::Verification(e.to_string()))?;
    legacy.set_metadata(
        METADATA_KEY,
        json!({"format": sparksmith_core::interface::FORMAT, "chunks": 1}),
    )?;
    legacy.set_metadata(&format!("{METADATA_KEY}.0"), json!({"text": small_text}))?;
    assert_eq!(read_metadata(&legacy)?, Some(exported.sidecar));
    Ok(())
}

#[test]
fn component_metadata_and_native_config_table_variants_round_trip_in_sc() -> Result<()> {
    let _context = crate::looks::test_context().map(|c| c.enter());
    let engine = Engine::demo().map_err(|e| Error::Verification(e.to_string()))?;
    let mut proj = engine.project().clone();

    let r1 = proj
        .instances
        .first()
        .ok_or_else(|| Error::Verification("missing R1".into()))?
        .id;
    let r2 = proj
        .instances
        .get(1)
        .ok_or_else(|| Error::Verification("missing R2".into()))?
        .id;

    let v1_id = proj
        .allocate()
        .map_err(|e| Error::Verification(e.to_string()))?;
    let v2_id = proj
        .allocate()
        .map_err(|e| Error::Verification(e.to_string()))?;

    proj.variants.list.push(AssemblyVariant {
        id: v1_id,
        name: "FullBuild".into(),
        overrides: BTreeMap::new(),
        reviews: BTreeMap::new(),
    });
    proj.variants.list.push(AssemblyVariant {
        id: v2_id,
        name: "NoR2".into(),
        overrides: BTreeMap::from([(
            r2,
            VariantOverride {
                population: Some(Population::NotPopulated),
                part: None,
            },
        )]),
        reviews: BTreeMap::new(),
    });
    // Keep active = None so Default builds both R1 and R2 and ConfigTable suppresses R2 in NoR2.
    proj.variants.active = None;
    let _ = r1;

    let model = project::build(&proj)?;
    let native = model
        .into_native()
        .ok_or_else(|| Error::Verification("missing native design".into()))?;

    // 1. Check per-component `io.sparksmith.component` metadata on placed components.
    let tagged_components: Vec<&Value> = native
        .session()
        .doc
        .components
        .iter()
        .filter_map(|c| c.metadata.0.get(COMPONENT_METADATA_KEY))
        .collect();
    assert!(
        !tagged_components.is_empty(),
        "expected placed components to carry io.sparksmith.component metadata"
    );
    for meta in &tagged_components {
        assert!(meta.get("refdes").and_then(Value::as_str).is_some());
        assert!(meta.get("value").and_then(Value::as_str).is_some());
        assert!(meta.get("mpn").and_then(Value::as_str).is_some());
        assert!(meta.get("footprint").and_then(Value::as_str).is_some());
        let side = meta
            .get("side")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Verification("missing side".into()))?;
        assert!(side == "top" || side == "bottom", "side={side}");
        assert_eq!(meta.get("dnp").and_then(Value::as_bool), Some(false));
    }

    // 2. Check native ConfigTable rows & deterministic FNV-1a row identities.
    let configs = &native.session().doc.configs;
    let row_names: Vec<&str> = configs.rows.iter().map(|r| r.name.as_str()).collect();
    assert!(row_names.contains(&"Default"), "rows={row_names:?}");
    assert!(row_names.contains(&"FullBuild"), "rows={row_names:?}");
    assert!(row_names.contains(&"NoR2"), "rows={row_names:?}");
    assert!(
        !configs.columns.is_empty(),
        "expected suppression columns for variant DNP toggles"
    );
    for row in &configs.rows {
        assert!(
            configs.row_identities.contains_key(&row.id),
            "missing deterministic FNV-1a row identity for row {}",
            row.name
        );
    }

    // Save to .sc, reopen, and activate the "NoR2" configuration cleanly.
    let dir = tempfile::tempdir()?;
    let sc_path = dir.path().join("variants.sc");
    let sc_str = sc_path
        .to_str()
        .ok_or_else(|| Error::Invalid("non-UTF8 path".into()))?;
    native.save_new(test_file(sc_str))?;

    let mut reopened = Native::open(sc_str)?;
    assert_eq!(reopened.evaluation_error(), None);
    let reopened_tagged = reopened
        .session()
        .doc
        .components
        .iter()
        .filter(|c| c.metadata.0.contains_key(COMPONENT_METADATA_KEY))
        .count();
    assert_eq!(reopened_tagged, tagged_components.len());
    assert_eq!(
        reopened.session().doc.configs.rows.len(),
        configs.rows.len()
    );
    let _ = reopened.activate_config_row("NoR2")?;
    assert_eq!(reopened.evaluation_error(), None);
    assert_eq!(
        reopened.session().doc.configs.active.as_deref(),
        Some("NoR2")
    );
    Ok(())
}

#[test]
fn asymmetric_via_tenting_covers_only_the_tented_side() -> Result<()> {
    let _context = crate::looks::test_context().map(|c| c.enter());
    let engine = Engine::demo().map_err(|e| Error::Verification(e.to_string()))?;
    let mut proj = engine.project().clone();
    let net = proj.nets[0].id;
    let via_id = proj
        .allocate()
        .map_err(|e| Error::Verification(e.to_string()))?;
    proj.vias.push(sparksmith_core::Via {
        id: via_id,
        net,
        position: crate::test_units::pt([20.0, 20.0]),
        drill_nm: crate::test_units::nm(0.3),
        diameter_nm: crate::test_units::nm(0.6),
        span: sparksmith_core::ViaSpan::Through,
        tenting: ViaTenting::Top,
        fill: Default::default(),
        backdrill: None,
        locked: false,
    });

    let cache = crate::models::imported::SourceCache::default();
    let model = project::build_flat(&proj, &cache, None, project::Flat::Meshed)?;
    let via_pick = model
        .sources
        .iter()
        .find(|s| s.via == Some(via_id))
        .map(|s| s.pick_id)
        .ok_or_else(|| Error::Verification("missing via source".into()))?;
    let via_geom: Vec<_> = model
        .geometry
        .iter()
        .filter(|g| g.item == Some(via_pick))
        .collect();
    // Top is tented -> MaskCap on Top, no MaskCap on Bottom.
    assert!(via_geom.iter().any(|g| {
        g.kind == crate::material::BodyKind::MaskCap
            && g.layer == Some(sparksmith_core::CopperLayer::Top)
    }));
    assert!(!via_geom.iter().any(|g| {
        g.kind == crate::material::BodyKind::MaskCap
            && g.layer == Some(sparksmith_core::CopperLayer::Bottom)
    }));
    // Bottom is untented -> PadFinish on Bottom (z < 0, none on tented Top), plus ViaBore.
    let laminate = proj.stackup.laminate_mm();
    assert!(
        via_geom
            .iter()
            .any(|g| { g.kind == crate::material::BodyKind::PadFinish && g.min[2] < 0.0 })
    );
    assert!(
        !via_geom
            .iter()
            .any(|g| { g.kind == crate::material::BodyKind::PadFinish && g.max[2] > laminate })
    );
    assert!(
        via_geom
            .iter()
            .any(|g| g.kind == crate::material::BodyKind::ViaBore)
    );
    Ok(())
}
