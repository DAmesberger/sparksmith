//! End-to-end tests for automatic deduplicated promotion of newly designed
//! custom/device-specific parts to `"My Local Library"` (`auto_promote`).
use super::*;
use crate::session::auto_promote::is_generic_passive_name;
use crate::session::sources::Sources;
use sparksmith_core::Engine;
use sparksmith_io::library_folder;
use sparksmith_io::settings::{
    DEFAULT_LOCAL_LIBRARY_DIR, DEFAULT_LOCAL_LIBRARY_NAME, LibrarySettings, SourceSetting,
    UserDirs, UserSettings, write_settings,
};
use sparksmith_io::shipped::ShippedLibrary;
use std::path::{Path, PathBuf};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The repository's shipped library root (`library/`).
fn repo_library() -> TestResult<PathBuf> {
    Ok(Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../library")
        .canonicalize()?)
}

/// Set up isolated `UserDirs` with a configured writable `"My Local Library"`
/// folder under `<temp>/data/local-library`.
fn setup_local_library(
    root: &Path,
    auto_save: bool,
) -> TestResult<(UserDirs, PathBuf, library_folder::Folder)> {
    let dirs = UserDirs {
        config: root.join("config"),
        cache: root.join("cache"),
    };
    let lib_dir = root.join("data").join(DEFAULT_LOCAL_LIBRARY_DIR);
    let folder = library_folder::create_folder(&lib_dir, DEFAULT_LOCAL_LIBRARY_NAME)?;
    let canonical = std::fs::canonicalize(&lib_dir)?;
    let settings = UserSettings {
        sources: vec![SourceSetting {
            path: canonical,
            enabled: true,
            writable: true,
            name: Some(DEFAULT_LOCAL_LIBRARY_NAME.into()),
        }],
        library: LibrarySettings {
            auto_save_designed_parts: auto_save,
            default_local_library_dismissed: false,
        },
        ..UserSettings::default()
    };
    write_settings(&dirs.settings_path(), &settings)?;
    Ok((dirs, lib_dir, folder))
}

fn session_with_dirs(dirs: &UserDirs, engine: Engine) -> TestResult<Session> {
    let mut session = Session::with_sources(engine, Sources::with_dirs(dirs.clone())?);
    session
        .engine_mut()
        .set_generators(super::generators::fixture_runtime());
    session.set_shipped(ShippedLibrary::at(&repo_library()?)?);
    Ok(session)
}

fn call(session: &mut Session, command: &str, mut params: Value) -> Value {
    if let Some(map) = params.as_object_mut()
        && !map.contains_key("expected_revision")
        && !matches!(
            command,
            "project.query" | "library.sources" | "library.rescan"
        )
    {
        map.insert(
            "expected_revision".into(),
            json!(session.engine().revision()),
        );
    }
    session.dispatch(json!({"command": command, "params": params}))
}

#[test]
fn generic_passive_name_filter_distinguishes_jellybeans_from_named_devices() {
    for jellybean in [
        "Resistor 0402",
        "Chip Resistor 0603",
        "Capacitor 0805",
        "Inductor 1206",
        "R_0402",
        "C0603",
        "Resistor 1.0 × 0.5 mm",
        "10k 0402 Resistor",
        "100nF 0603 MLCC Capacitor",
    ] {
        assert!(
            is_generic_passive_name(jellybean),
            "expected jellybean: {jellybean}"
        );
    }
    for custom in [
        "TPS562201",
        "AP2112K-3.3TRG1",
        "ESP32-S3-WROOM-1",
        "Yageo RC0402FR-0710KL",
        "USB-C 16-pin Receptacle",
        "BME280 Pressure Sensor",
    ] {
        assert!(
            !is_generic_passive_name(custom),
            "expected device-specific: {custom}"
        );
    }
}

/// End-to-end: Project A generates a custom device-specific IC -> auto-promoted
/// to `"My Local Library"` -> fresh empty Project B `library.search` finds it ->
/// `library.place_from_folder` reuses it with 0 regeneration; re-promoting the
/// same MPN / part_key / name yields 0 duplicates; generic jellybean 0402
/// resistor is NOT promoted.
#[test]
fn custom_part_auto_promotes_and_reuses_across_projects_without_duplicates_or_jellybeans()
-> TestResult {
    let temp = tempfile::tempdir()?;
    let (dirs, lib_dir, folder) = setup_local_library(temp.path(), true)?;

    // Project A: generate a generic jellybean 0402 resistor -> must NOT promote.
    let mut project_a = session_with_dirs(&dirs, Engine::default())?;
    let jelly = call(
        &mut project_a,
        "library.generate_part",
        json!({
            "generator": "chip",
            "scope": "component",
            "preset": "resistor-0402",
        }),
    );
    assert_eq!(jelly["ok"], true, "{jelly}");
    let after_jelly = library_folder::read_records(&folder)?;
    assert!(
        after_jelly.is_empty(),
        "generic 0402 resistor must not pollute My Local Library: {after_jelly:?}"
    );

    // Project A: generate a device-specific IC (`gull-wing` SOIC-8 regulator
    // with explicit manufacturer=MPN) -> auto-promotes full bundle to My Local Library.
    let made = call(
        &mut project_a,
        "library.generate_part",
        json!({
            "generator": "gull-wing",
            "scope": "component",
            "preset": "gull-wing-soic-8-3.9",
            "name": "AP2112K-3.3TRG1",
            "params": {"part_numbers": ["Diodes Incorporated=AP2112K-3.3TRG1"]},
        }),
    );
    assert_eq!(made["ok"], true, "{made}");
    let records_after_first = library_folder::read_records(&folder)?;
    assert!(
        !records_after_first.is_empty(),
        "custom regulator should be auto-promoted to My Local Library"
    );
    let first_record_count = records_after_first.len();
    assert!(
        records_after_first
            .iter()
            .any(|r| r.record.kind == sparksmith_core::DefinitionKind::Part),
        "Part record should be written in bundle"
    );
    assert!(
        records_after_first
            .iter()
            .any(|r| r.record.kind == sparksmith_core::DefinitionKind::Component),
        "Component record should be written in bundle"
    );

    // Project B (brand-new empty project): `library.search` immediately finds
    // the auto-promoted part in My Local Library, and `library.place_from_folder`
    // places it with zero regeneration!
    let mut project_b = session_with_dirs(&dirs, Engine::default())?;
    assert!(project_b.engine().project().library.generated.is_empty());
    let search = call(
        &mut project_b,
        "project.query",
        json!({
            "query": "library.search",
            "params": {"query": "AP2112K-3.3TRG1", "limit": 10},
        }),
    );
    assert_eq!(search["ok"], true, "{search}");
    let results = search["result"]["result"]["results"]
        .as_array()
        .ok_or("search results array")?;
    let hit = results
        .iter()
        .find(|row| row["entry"]["mpn"] == "AP2112K-3.3TRG1")
        .ok_or_else(|| format!("expected AP2112K-3.3TRG1 in Project B search: {search}"))?;
    let library_id = hit["entry"]["source"]["library"].clone();
    let source_lineage = hit["entry"]["source_lineage"].clone();
    assert!(library_id.is_string(), "{hit}");
    assert!(source_lineage.is_string(), "{hit}");

    let placed = call(
        &mut project_b,
        "library.place_from_folder",
        json!({
            "library": library_id,
            "lineage": source_lineage,
            "position": [25.0, 25.0],
        }),
    );
    assert_eq!(placed["ok"], true, "{placed}");
    assert_eq!(
        project_b.engine().project().instances.len(),
        1,
        "reused part should be placed on schematic"
    );
    assert!(
        project_b.engine().project().library.generated.is_empty(),
        "reusing from My Local Library must perform zero regeneration"
    );

    // Project C: generating the exact same MPN (even with differing case/spaces)
    // must deduplicate and write 0 duplicate entries into My Local Library!
    let mut project_c = session_with_dirs(&dirs, Engine::default())?;
    let dup_mpn = call(
        &mut project_c,
        "library.generate_part",
        json!({
            "generator": "gull-wing",
            "scope": "component",
            "preset": "gull-wing-soic-8-3.9",
            "name": "AP2112K-3.3TRG1",
            "params": {"part_numbers": ["  diodes incorporated = ap2112k-3.3trg1 "]},
        }),
    );
    assert_eq!(dup_mpn["ok"], true, "{dup_mpn}");
    let records_after_dup = library_folder::read_records(&folder)?;
    assert_eq!(
        records_after_dup.len(),
        first_record_count,
        "re-generating identical (manufacturer, mpn) must create 0 duplicate records"
    );

    // Project D: component-only generated custom IC (no MPN) promotes once and
    // deduplicates by generator `part_key` on repeat.
    let mut project_d1 = session_with_dirs(&dirs, Engine::default())?;
    let ic1 = call(
        &mut project_d1,
        "library.generate_part",
        json!({
            "generator": "no-lead",
            "scope": "component",
            "preset": "no-lead-qfn-16-3x3-0.5",
            "name": "TPS562201-QFN16",
        }),
    );
    assert_eq!(ic1["ok"], true, "{ic1}");
    let count_after_ic1 = library_folder::read_records(&folder)?.len();
    assert!(
        count_after_ic1 > first_record_count,
        "custom QFN-16 IC should auto-promote"
    );

    let mut project_d2 = session_with_dirs(&dirs, Engine::default())?;
    let ic2 = call(
        &mut project_d2,
        "library.generate_part",
        json!({
            "generator": "no-lead",
            "scope": "component",
            "preset": "no-lead-qfn-16-3x3-0.5",
            "name": "TPS562201-QFN16-Alias",
        }),
    );
    assert_eq!(ic2["ok"], true, "{ic2}");
    assert_eq!(
        library_folder::read_records(&folder)?.len(),
        count_after_ic1,
        "identical generator part_key must deduplicate even under a different alias"
    );

    // Ensure the folder path on disk matches `<data>/local-library`.
    assert!(lib_dir.join(library_folder::MANIFEST_FILE).is_file());
    Ok(())
}

/// Guardrail: unpublished drafts (draft-only Parts/Components OR published
/// lineages with pending unpublished draft edits) are NEVER auto-promoted to
/// `"My Local Library"`, and only promote once explicitly published via
/// `library.publish`.
#[test]
fn unpublished_drafts_are_never_auto_promoted_until_published() -> TestResult {
    let temp = tempfile::tempdir()?;
    let (dirs, _, folder) = setup_local_library(temp.path(), true)?;
    let mut session = session_with_dirs(&dirs, Engine::default())?;

    // Create a published base component (generic 0402 resistor, so it is not
    // auto-promoted on its own) with no open draft to test drafting a Part.
    let base = call(
        &mut session,
        "library.generate_part",
        json!({
            "generator": "chip",
            "scope": "component",
            "preset": "resistor-0402",
        }),
    );
    assert_eq!(base["ok"], true, "{base}");
    assert!(library_folder::read_records(&folder)?.is_empty());

    let (comp_id, comp_rev, binding_id) = {
        let comp = *session
            .engine()
            .project()
            .library
            .latest_components()
            .first()
            .ok_or("generated component")?;
        let binding_id = comp
            .definition
            .implementations
            .first()
            .map(|b| b.id)
            .ok_or("generated binding")?;
        (comp.id, comp.revision, binding_id)
    };

    // 1. Draft a new manufacturer Part (unpublished!).
    let drafted = call(
        &mut session,
        "project.apply",
        json!({
            "operation": {
                "editor": "Library",
                "operation": {
                    "command": "library.draft_part",
                    "params": {
                        "component": comp_id,
                        "binding": binding_id,
                        "manufacturer": "Diodes Incorporated",
                        "mpn": "AP2112K-3.3TRG1",
                    }
                }
            }
        }),
    );
    assert_eq!(drafted["ok"], true, "{drafted}");
    let draft_part_id: DefinitionId =
        serde_json::from_value(drafted["result"]["outcome"]["id"].clone())?;

    // Must NOT be promoted while unpublished, even if helper is invoked directly!
    assert!(
        library_folder::read_records(&folder)?.is_empty(),
        "drafting a Part must never auto-promote it"
    );
    assert_eq!(
        session.promote_to_default_local_library(draft_part_id),
        None,
        "direct promote helper must refuse unpublished drafts"
    );

    // 2. Also open a draft on the underlying component: while component has an
    //    open draft, even a direct call must refuse it.
    let comp_drafted = call(
        &mut session,
        "project.apply",
        json!({
            "operation": {
                "editor": "Library",
                "operation": {
                    "command": "library.draft_from",
                    "params": {
                        "revision": {
                            "kind": "component",
                            "id": comp_id,
                            "revision": comp_rev,
                        }
                    }
                }
            }
        }),
    );
    assert_eq!(comp_drafted["ok"], true, "{comp_drafted}");
    assert_eq!(
        session.promote_to_default_local_library(comp_id),
        None,
        "component with open unpublished draft must not auto-promote"
    );
    assert!(library_folder::read_records(&folder)?.is_empty());

    // Discard the component draft and explicitly publish the Part draft.
    let discarded = call(
        &mut session,
        "project.apply",
        json!({
            "operation": {
                "editor": "Library",
                "operation": {
                    "command": "library.discard_draft",
                    "params": {"id": comp_id}
                }
            }
        }),
    );
    assert_eq!(discarded["ok"], true, "{discarded}");

    let published = call(
        &mut session,
        "project.apply",
        json!({
            "operation": {
                "editor": "Library",
                "operation": {
                    "command": "library.publish",
                    "params": {"drafts": [draft_part_id], "close": true}
                }
            }
        }),
    );
    assert_eq!(published["ok"], true, "{published}");

    // NOW it is published and auto-promoted into My Local Library!
    let records = library_folder::read_records(&folder)?;
    assert!(
        records
            .iter()
            .any(|r| r.record.kind == sparksmith_core::DefinitionKind::Part),
        "publishing the Part must auto-promote it to My Local Library"
    );
    Ok(())
}

/// Auto-save opt-out (`auto_save_designed_parts: false`) and isolated headless
/// sessions without `"My Local Library"` perform clean no-ops.
#[test]
fn auto_promote_respects_opt_out_and_missing_local_library() -> TestResult {
    let temp = tempfile::tempdir()?;
    let (dirs, _, folder) = setup_local_library(temp.path(), false)?;
    let mut opted_out = session_with_dirs(&dirs, Engine::default())?;
    let made = call(
        &mut opted_out,
        "library.generate_part",
        json!({
            "generator": "no-lead",
            "scope": "component",
            "preset": "no-lead-qfn-16-3x3-0.5",
            "name": "OPT-OUT-IC",
        }),
    );
    assert_eq!(made["ok"], true, "{made}");
    assert!(
        library_folder::read_records(&folder)?.is_empty(),
        "auto_save_designed_parts=false must not write to My Local Library"
    );

    // Isolated session without any configured sources is a clean no-op.
    let mut isolated = Session::fixture(Engine::demo()?);
    let comp_id = isolated
        .engine()
        .project()
        .library
        .latest_components()
        .first()
        .map(|c| c.id)
        .ok_or("demo component")?;
    assert_eq!(isolated.promote_to_default_local_library(comp_id), None);
    Ok(())
}
