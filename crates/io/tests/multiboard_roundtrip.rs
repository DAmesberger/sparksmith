//! Wave 0A regression suite: full multi-board and non-default-board round-trip
//! safety across ZIP Save, Save twice, Save As, folder Save / Save twice,
//! autosave recovery, and single-board sync fail-closed guards.
//!
//! Ports every invariant of `review/2026-12-15/board-roundtrip.py` and extends
//! it to verify EVERY untouched sibling board file byte-for-byte, assemblies,
//! mechanical files, extensions, and sibling-referenced content-addressed assets.
use serde_json::{Value, json};
use sparksmith_core::Engine;
use sparksmith_core::format::files::{ASSET_FOLDER, FileSet};
use sparksmith_core::format::{
    BoardManifestEntry, EditorFile, LoadMode, MANIFEST_PATH, active_board_id,
    decode_board_from_tree, decode_tree, encode_tree_with_board_id,
};
use sparksmith_core::model::assembly_link::{
    AssemblyLink, AssemblyLinkId, ClearanceEnvelope, ClearanceGrid,
};
use sparksmith_core::model::{BoardText, Layer};
use sparksmith_core::units::{Nm, PointNm};
use sparksmith_io::recovery::{self, RecoveryStore};
use sparksmith_io::{
    WriteProtected, encode_board_container_bytes, encode_container_bytes,
    encode_multi_board_container_bytes, open_multi_board_project, open_project, save_document,
    save_project, save_project_folder, write_project, write_project_folder,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct BoardSpec {
    slug: &'static str,
    name: &'static str,
    title: &'static str,
    width_mm: i64,
    with_clearance_asset: bool,
    with_board_text: bool,
}

fn build_board(spec: &BoardSpec) -> Fallible<EditorFile> {
    let mut file = Engine::demo()?.to_file();
    file.project.name = "Multi-Board Fixture".into();
    file.project.production.project_id = Some("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".into());
    let board_guid = match spec.slug {
        "main" => "11111111-1111-4111-8111-111111111111",
        "sensor" => "22222222-2222-4222-8222-222222222222",
        _ => "33333333-3333-4333-8333-333333333333",
    };
    file.project.production.board_id = Some(board_guid.into());
    file.project.properties.title = spec.title.into();
    file.project.board_size =
        PointNm::new(Nm::new(spec.width_mm * 1_000_000)?, Nm::new(40_000_000)?);
    if spec.with_board_text {
        let id = file.project.next_id;
        file.project.next_id += 1;
        file.project.board_texts.push(BoardText {
            id,
            text: format!("LABEL {}", spec.slug),
            position: PointNm::new(Nm::new(4_000_000)?, Nm::new(4_000_000)?),
            height_nm: Nm::new(1_200_000)?,
            rotation: Default::default(),
            side: Layer::Top,
        });
    }
    if spec.with_clearance_asset {
        let link_id = AssemblyLinkId(file.project.next_assembly_link);
        file.project.next_assembly_link += 1;
        let grid = ClearanceGrid {
            origin: PointNm::ORIGIN,
            step_nm: Nm::new(1_000_000)?,
            cols: 2,
            rows: 2,
            top_nm: vec![Some(Nm::new(spec.width_mm * 100_000)?); 4],
            bottom_nm: vec![None; 4],
        };
        file.project.assembly_links.push(AssemblyLink {
            id: link_id,
            label: format!("linked-design-{}", spec.slug),
            assembly_hint: "linked-design.solidcraft".into(),
            design_hint: "board.solidcraft".into(),
            component: "pcb".into(),
            file_sha256: sparksmith_core::ids::ContentHash([0xAA; 32]),
            board_revision: Some(1),
            board_sha256: Some(sparksmith_core::ids::ContentHash([0xBB; 32])),
            next_ref: 1,
            references: Vec::new(),
            bindings: Vec::new(),
            consumers: Vec::new(),
            unexported: Vec::new(),
            cycles: Vec::new(),
            agreed: Vec::new(),
            clearance: Some(ClearanceEnvelope {
                source_sha256: Some(sparksmith_core::ids::ContentHash([0xCC; 32])),
                grid,
            }),
        });
    }
    Ok(file)
}

fn encode_manifest_layout_b(manifest: &mut Value) -> Fallible<Vec<u8>> {
    if let Some(obj) = manifest.as_object_mut() {
        obj.remove("format");
        obj.remove("version");
    }
    Ok(sparksmith_core::format::layout::write_document(
        &sparksmith_core::format::records::PROJECT_MANIFEST,
        sparksmith_core::format::FILE_VERSION,
        manifest,
    )?)
}

fn build_multiboard_tree(specs: &[BoardSpec]) -> Fallible<FileSet> {
    let mut combined = FileSet::new();
    let mut boards_json = Vec::new();
    for (idx, spec) in specs.iter().enumerate() {
        let board_file = build_board(spec)?;
        let board_tree = encode_tree_with_board_id(&board_file, spec.slug)?;
        let prefix = format!("boards/{}/", spec.slug);
        for (path, bytes) in board_tree.iter() {
            if (idx == 0 || path.starts_with(&prefix) || path.starts_with(ASSET_FOLDER))
                && combined.get(path).is_none()
            {
                combined.insert(path, bytes.clone())?;
            }
        }
        boards_json.push(serde_json::to_value(BoardManifestEntry {
            id: spec.slug.into(),
            name: spec.name.into(),
            path: format!("boards/{}", spec.slug),
        })?);
    }

    let manifest_raw = combined
        .get(MANIFEST_PATH)
        .ok_or("missing manifest")?
        .as_slice()
        .to_vec();
    let mut manifest: Value = serde_json::from_slice(&manifest_raw)?;
    manifest["boards"] = Value::Array(boards_json);
    manifest["assemblies"] = json!([{
        "id": "main-asm",
        "name": "System Assembly",
        "path": "assemblies/system.json"
    }]);
    manifest["mechanical"] = json!([{
        "id": "shell",
        "path": "mechanical/shell.solidcraft"
    }]);
    manifest["extensions"] = json!({
        "com.example.multiboard": { "order_checked": true }
    });
    let manifest_bytes = encode_manifest_layout_b(&mut manifest)?;
    combined.insert_text(MANIFEST_PATH, manifest_bytes)?;
    combined.insert_text(
        "assemblies/system.json",
        b"{\"format\":\"sparksmith/assembly\",\"version\":1,\"mates\":[]}\n".to_vec(),
    )?;
    combined.insert_binary(
        "mechanical/shell.solidcraft",
        vec![0x50, 0x4B, 0x03, 0x04, 0xDE, 0xAD, 0xBE, 0xEF],
    )?;
    Ok(combined)
}

fn write_raw_zip(path: &Path, tree: &FileSet) -> Fallible {
    let file = File::create(path)?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, bytes) in tree.iter() {
        zip.start_file(name, opts)?;
        zip.write_all(bytes.as_slice())?;
    }
    zip.finish()?;
    Ok(())
}

fn read_zip_entries(path: &Path) -> Fallible<BTreeMap<String, Vec<u8>>> {
    let mut archive = ZipArchive::new(File::open(path)?)?;
    let mut entries = BTreeMap::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name()?.into_owned();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        entries.insert(name, buf);
    }
    Ok(entries)
}

fn read_folder_entries(root: &Path) -> Fallible<BTreeMap<String, Vec<u8>>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Fallible {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let full = entry.path();
            if full.is_dir() {
                walk(base, &full, out)?;
            } else {
                let rel = full
                    .strip_prefix(base)?
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read(&full)?);
            }
        }
        Ok(())
    }
    let mut entries = BTreeMap::new();
    walk(root, root, &mut entries)?;
    Ok(entries)
}

fn assert_container_invariants(
    label: &str,
    before: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
    specs: &[BoardSpec],
    expected_project_name: &str,
) -> Fallible {
    let before_manifest: Value =
        serde_json::from_slice(before.get(MANIFEST_PATH).ok_or("before manifest")?)?;
    let after_manifest: Value =
        serde_json::from_slice(after.get(MANIFEST_PATH).ok_or("after manifest")?)?;

    assert_eq!(
        after_manifest["name"],
        Value::String(expected_project_name.to_owned()),
        "{label}: project name mismatch"
    );
    assert_eq!(
        after_manifest["boards"], before_manifest["boards"],
        "{label}: manifest boards list/order changed"
    );
    assert_eq!(
        after_manifest["assemblies"], before_manifest["assemblies"],
        "{label}: manifest assemblies changed"
    );
    assert_eq!(
        after_manifest["mechanical"], before_manifest["mechanical"],
        "{label}: manifest mechanical changed"
    );
    assert_eq!(
        after_manifest["extensions"], before_manifest["extensions"],
        "{label}: manifest extensions changed"
    );

    if !specs.iter().any(|s| s.slug == "main") {
        assert!(
            after.keys().all(|k| !k.starts_with("boards/main/")),
            "{label}: stray boards/main/ directory created"
        );
    }

    for spec in specs {
        let prop_path = format!("boards/{}/properties.json", spec.slug);
        let props: Value = serde_json::from_slice(
            after
                .get(&prop_path)
                .ok_or_else(|| format!("{label}: missing {prop_path}"))?,
        )?;
        assert_eq!(
            props["title"],
            Value::String(spec.title.to_owned()),
            "{label}: board {} title clobbered",
            spec.slug
        );
    }

    let active_prefix = format!("boards/{}/", specs[0].slug);
    for (path, before_bytes) in before {
        if path == MANIFEST_PATH || path.starts_with(&active_prefix) {
            continue;
        }
        let after_bytes = after
            .get(path)
            .ok_or_else(|| format!("{label}: missing preserved entry {path}"))?;
        assert_eq!(
            after_bytes, before_bytes,
            "{label}: untouched entry {path} mutated"
        );
    }

    // Re-decode EVERY board in the saved tree to verify full referential integrity.
    let mut fs = FileSet::new();
    for (path, bytes) in after {
        if path.starts_with(ASSET_FOLDER) {
            fs.insert(
                path,
                sparksmith_core::format::files::FileBytes::Asset(
                    sparksmith_core::library::bundle::AssetBytes::new(bytes.clone()),
                ),
            )?;
        } else if path.starts_with("mechanical/") && !path.ends_with(".interface.json") {
            fs.insert_binary(path, bytes.clone())?;
        } else {
            fs.insert_text(path, bytes.clone())?;
        }
    }
    for spec in specs {
        let decoded = decode_board_from_tree(&fs, Some(spec.slug), LoadMode::Full)?;
        assert_eq!(decoded.project.name, expected_project_name);
        assert_eq!(decoded.project.properties.title, spec.title);
    }
    Ok(())
}

#[test]
fn multiboard_and_non_main_survive_save_save_twice_save_as_folder_and_recovery() -> Fallible {
    let cases: &[(&str, &[BoardSpec])] = &[
        (
            "main-first",
            &[
                BoardSpec {
                    slug: "main",
                    name: "Main",
                    title: "main unique title",
                    width_mm: 60,
                    with_clearance_asset: false,
                    with_board_text: true,
                },
                BoardSpec {
                    slug: "sensor",
                    name: "Sensor",
                    title: "sensor unique title",
                    width_mm: 30,
                    with_clearance_asset: true,
                    with_board_text: true,
                },
            ],
        ),
        (
            "sensor-first",
            &[
                BoardSpec {
                    slug: "sensor",
                    name: "Sensor",
                    title: "sensor unique title",
                    width_mm: 30,
                    with_clearance_asset: false,
                    with_board_text: true,
                },
                BoardSpec {
                    slug: "main",
                    name: "Main",
                    title: "main unique title",
                    width_mm: 60,
                    with_clearance_asset: true,
                    with_board_text: true,
                },
            ],
        ),
        (
            "single-sensor",
            &[BoardSpec {
                slug: "sensor",
                name: "Sensor Only",
                title: "sensor only unique title",
                width_mm: 35,
                with_clearance_asset: true,
                with_board_text: true,
            }],
        ),
        (
            "no-main",
            &[
                BoardSpec {
                    slug: "power",
                    name: "Power",
                    title: "power unique title",
                    width_mm: 50,
                    with_clearance_asset: false,
                    with_board_text: true,
                },
                BoardSpec {
                    slug: "sensor",
                    name: "Sensor",
                    title: "sensor unique title",
                    width_mm: 30,
                    with_clearance_asset: true,
                    with_board_text: true,
                },
            ],
        ),
    ];

    for &(case_name, specs) in cases {
        let dir = tempfile::tempdir()?;
        let zip_path = dir.path().join(format!("{case_name}.sparksmith"));
        let initial_tree = build_multiboard_tree(specs)?;
        write_raw_zip(&zip_path, &initial_tree)?;
        let before_entries = read_zip_entries(&zip_path)?;

        // 1. Open -> rename project -> Save in place (ZIP)
        let (mut file, id0) = open_project(&zip_path)?;
        assert_eq!(active_board_id(&file), specs[0].slug);
        // Production board-targeted and multi-board encoders succeed for valid IDs
        // and refuse malformed IDs (underscore, double-hyphen, trailing hyphen).
        let board_zip = encode_board_container_bytes(&file, specs[0].slug)?;
        assert!(!board_zip.is_empty());
        assert!(encode_board_container_bytes(&file, "sensor_aux").is_err());
        assert!(encode_board_container_bytes(&file, "a--b").is_err());
        assert!(encode_board_container_bytes(&file, "a-").is_err());
        let (multi_loaded, _) = open_multi_board_project(&zip_path)?;
        assert!(!encode_multi_board_container_bytes(&multi_loaded)?.is_empty());

        file.project.name = format!("{case_name} renamed 1");
        let id1 = save_project(&zip_path, &file, Some(id0))?;
        let after_save1 = read_zip_entries(&zip_path)?;
        assert_container_invariants(
            &format!("{case_name}/zip-save-1"),
            &before_entries,
            &after_save1,
            specs,
            &format!("{case_name} renamed 1"),
        )?;

        // 2. Save twice in place (ZIP) using DiskIdentity from first save
        file.project.name = format!("{case_name} renamed 2");
        let saved_doc = save_document(
            &zip_path,
            &file.clone().into_document(),
            Some(id1),
            "",
            None,
            WriteProtected::Refuse,
        )?;
        let after_save2 = read_zip_entries(&zip_path)?;
        assert_container_invariants(
            &format!("{case_name}/zip-save-2"),
            &before_entries,
            &after_save2,
            specs,
            &format!("{case_name} renamed 2"),
        )?;
        assert_eq!(
            std::fs::read(&zip_path)?,
            encode_container_bytes(&EditorFile::from_document(&saved_doc.document))?,
            "{case_name}: saved ZIP must match encode_container_bytes"
        );

        // 3. Save As to a brand-new ZIP path (no existing archive at destination)
        let save_as_path = dir.path().join(format!("{case_name}-copy.sparksmith"));
        let mut copy_file = EditorFile::from_document(&saved_doc.document);
        copy_file.project.name = format!("{case_name} save-as");
        write_project(&save_as_path, &copy_file)?;
        let after_save_as = read_zip_entries(&save_as_path)?;
        assert_container_invariants(
            &format!("{case_name}/zip-save-as"),
            &before_entries,
            &after_save_as,
            specs,
            &format!("{case_name} save-as"),
        )?;

        // 4. Folder Save (brand-new folder) -> edit & delete optional active-board file -> Save twice
        let folder_path = dir.path().join(format!("{case_name}-folder.sparksmith"));
        let mut folder_file = copy_file.clone();
        folder_file.project.name = format!("{case_name} folder 1");
        let fid1 = write_project_folder(&folder_path, &folder_file)?;
        let after_folder1 = read_folder_entries(&folder_path)?;
        assert_container_invariants(
            &format!("{case_name}/folder-save-1"),
            &before_entries,
            &after_folder1,
            specs,
            &format!("{case_name} folder 1"),
        )?;

        // Delete active board's optional board_texts.jsonl and rename -> save twice in folder.
        let (mut reopened_folder, fid_reopened) = open_project(&folder_path)?;
        assert_eq!(fid_reopened, fid1);
        reopened_folder.project.name = format!("{case_name} folder 2");
        reopened_folder.project.board_texts.clear();
        let fid2 = save_project_folder(&folder_path, &reopened_folder, Some(fid1))?;
        let active_texts = folder_path.join(format!("boards/{}/board-texts.jsonl", specs[0].slug));
        assert!(
            !active_texts.exists(),
            "{case_name}: cleared optional active-board file should be removed"
        );
        let after_folder2 = read_folder_entries(&folder_path)?;
        assert_container_invariants(
            &format!("{case_name}/folder-save-2"),
            &before_entries,
            &after_folder2,
            specs,
            &format!("{case_name} folder 2"),
        )?;
        assert_eq!(open_project(&folder_path)?.1, fid2);

        // 5. Recovery roundtrip: write recovery snapshot -> list -> restore -> Save to new ZIP
        let rec_dir = dir.path().join("recovery");
        let mut recovered_edit = copy_file.clone();
        recovered_edit.project.name = format!("{case_name} recovered");
        {
            let mut store = RecoveryStore::new(&rec_dir)?;
            store.write(&recovered_edit, Some(&zip_path))?;
        }
        let listing = recovery::list(&rec_dir)?;
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(
            listing.entries[0].project_name,
            format!("{case_name} recovered")
        );
        let (record, _snap) = recovery::restore(&rec_dir, &listing.entries[0].snapshot)?;
        assert_eq!(active_board_id(&record.document), specs[0].slug);

        let recovered_saved_path = dir
            .path()
            .join(format!("{case_name}-from-recovery.sparksmith"));
        write_project(&recovered_saved_path, &record.document)?;
        let after_recovery = read_zip_entries(&recovered_saved_path)?;
        assert_container_invariants(
            &format!("{case_name}/recovery-roundtrip"),
            &before_entries,
            &after_recovery,
            specs,
            &format!("{case_name} recovered"),
        )?;
    }

    Ok(())
}

/// Port of `review/2026-12-15/board-roundtrip.py` directly against the
/// committed `examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith`!
#[test]
fn esp32_example_board_roundtrip_py_invariants_pass_for_both_orders() -> Fallible {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let example_path = root.join("examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let mut base_entries = read_zip_entries(&example_path)?;
    let main_entry = serde_json::from_slice::<Value>(
        base_entries.get(MANIFEST_PATH).ok_or("example manifest")?,
    )?["boards"][0]
        .clone();
    let sensor_entry = json!({"id": "sensor", "name": "Sensor", "path": "boards/sensor"});

    // Duplicate boards/main/* -> boards/sensor/* and stamp distinct per-board titles.
    let main_entries: Vec<(String, Vec<u8>)> = base_entries
        .iter()
        .filter(|(k, _)| k.starts_with("boards/main/"))
        .map(|(k, v)| (k.replace("boards/main/", "boards/sensor/"), v.clone()))
        .collect();
    for (k, v) in main_entries {
        base_entries.insert(k, v);
    }
    for slug in ["main", "sensor"] {
        let prop_path = format!("boards/{slug}/properties.json");
        let raw = std::str::from_utf8(base_entries.get(&prop_path).ok_or("properties")?)?;
        let updated = raw.replace("ESP32-S31 dev board", &format!("{slug} unique title"));
        base_entries.insert(prop_path, updated.into_bytes());
    }

    let dir = tempfile::tempdir()?;
    let mut manifest_val: Value =
        serde_json::from_slice(base_entries.get(MANIFEST_PATH).ok_or("manifest")?)?;

    for (first, second, first_slug) in [
        (&main_entry, &sensor_entry, "main"),
        (&sensor_entry, &main_entry, "sensor"),
    ] {
        let mut entries = base_entries.clone();
        manifest_val["boards"] = json!([first, second]);
        let mbytes = encode_manifest_layout_b(&mut manifest_val)?;
        entries.insert(MANIFEST_PATH.into(), mbytes);

        let work = dir
            .path()
            .join(format!("{first_slug}-first-edit.sparksmith"));
        {
            let mut zip = ZipWriter::new(File::create(&work)?);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, bytes) in &entries {
                zip.start_file(name, opts)?;
                zip.write_all(bytes)?;
            }
            zip.finish()?;
        }

        let (mut opened, disk_id) = open_project(&work)?;
        opened.project.name = format!("ESP32 Renamed ({first_slug}-first)");
        save_project(&work, &opened, Some(disk_id))?;

        let after = read_zip_entries(&work)?;
        let before_m: Value = serde_json::from_slice(&entries[MANIFEST_PATH])?;
        let after_m: Value = serde_json::from_slice(&after[MANIFEST_PATH])?;
        assert_ne!(before_m["name"], after_m["name"]);
        assert_eq!(before_m["boards"], after_m["boards"]);

        for slug in ["main", "sensor"] {
            let p = format!("boards/{slug}/properties.json");
            let title = serde_json::from_slice::<Value>(&after[&p])?["title"]
                .as_str()
                .ok_or("title")?
                .to_owned();
            assert_eq!(title, format!("{slug} unique title"));
        }

        // Every untouched sibling board file is 100% byte-for-byte identical.
        let untouched_prefix = if first_slug == "main" {
            "boards/sensor/"
        } else {
            "boards/main/"
        };
        let mut checked_sibling_files = 0usize;
        for (path, before_bytes) in &entries {
            if path.starts_with(untouched_prefix) {
                checked_sibling_files += 1;
                assert_eq!(
                    after.get(path),
                    Some(before_bytes),
                    "{first_slug}-first: untouched sibling {path} changed"
                );
            }
        }
        assert!(
            checked_sibling_files >= 18,
            "expected >= 18 sibling files, checked {checked_sibling_files}"
        );
        // Re-decode directly via decode_tree to ensure strict validity.
        let mut fs = FileSet::new();
        for (path, bytes) in &after {
            if path.starts_with(ASSET_FOLDER) {
                fs.insert(
                    path,
                    sparksmith_core::format::files::FileBytes::Asset(
                        sparksmith_core::library::bundle::AssetBytes::new(bytes.clone()),
                    ),
                )?;
            } else {
                fs.insert_text(path, bytes.clone())?;
            }
        }
        let _ = decode_tree(&fs, LoadMode::Full)?;
    }
    Ok(())
}

/// S1 multi-board container I/O: atomic ZIP & F4 folder save/reopen/Save As,
/// simultaneous edits across ALL boards, multi-board recovery snapshot, and
/// board removal pruning across `[main, sensor]`, `[sensor, main]`, single
/// non-`main` `[sensor]`, and `[power, sensor]`.
#[test]
fn multi_board_file_zip_folder_save_reopen_save_as_recovery_and_prune() -> Fallible {
    use sparksmith_io::{
        open_multi_board_project, save_multi_board_project, save_multi_board_project_folder,
        write_multi_board_project, write_multi_board_project_folder,
    };

    let cases: &[(&str, &[BoardSpec])] = &[
        (
            "main-sensor",
            &[
                BoardSpec {
                    slug: "main",
                    name: "Main",
                    title: "Main Rev A",
                    width_mm: 60,
                    with_clearance_asset: true,
                    with_board_text: true,
                },
                BoardSpec {
                    slug: "sensor",
                    name: "Sensor",
                    title: "Sensor Rev A",
                    width_mm: 30,
                    with_clearance_asset: true,
                    with_board_text: true,
                },
            ],
        ),
        (
            "sensor-main",
            &[
                BoardSpec {
                    slug: "sensor",
                    name: "Sensor",
                    title: "Sensor First",
                    width_mm: 32,
                    with_clearance_asset: false,
                    with_board_text: true,
                },
                BoardSpec {
                    slug: "main",
                    name: "Main",
                    title: "Main Second",
                    width_mm: 64,
                    with_clearance_asset: true,
                    with_board_text: true,
                },
            ],
        ),
        (
            "single-sensor",
            &[BoardSpec {
                slug: "sensor",
                name: "Sensor Solo",
                title: "Solo Sensor",
                width_mm: 34,
                with_clearance_asset: true,
                with_board_text: true,
            }],
        ),
        (
            "power-sensor",
            &[
                BoardSpec {
                    slug: "power",
                    name: "Power",
                    title: "Power Board",
                    width_mm: 52,
                    with_clearance_asset: true,
                    with_board_text: true,
                },
                BoardSpec {
                    slug: "sensor",
                    name: "Sensor",
                    title: "Sensor Board",
                    width_mm: 28,
                    with_clearance_asset: true,
                    with_board_text: true,
                },
            ],
        ),
    ];

    for &(case_name, specs) in cases {
        let dir = tempfile::tempdir()?;
        let zip_path = dir.path().join(format!("{case_name}.sparksmith"));
        let initial_tree = build_multiboard_tree(specs)?;
        write_raw_zip(&zip_path, &initial_tree)?;

        // 1. Open ALL boards into MultiBoardFile, edit EVERY board simultaneously, Save in place (ZIP).
        let (mut multi, id0) = open_multi_board_project(&zip_path)?;
        assert_eq!(
            multi.board_ids(),
            specs.iter().map(|s| s.slug).collect::<Vec<_>>()
        );
        multi.name = format!("{case_name} Edited");
        for spec in specs {
            let b = multi.board_mut(spec.slug).ok_or("missing board")?;
            b.project.properties.title = format!("{} v2", spec.title);
            b.project.board_size = PointNm::new(
                Nm::new((spec.width_mm + 5) * 1_000_000)?,
                Nm::new(42_000_000)?,
            );
        }
        let id1 = save_multi_board_project(&zip_path, &multi, Some(id0))?;
        let (reopened_zip, id1_read) = open_multi_board_project(&zip_path)?;
        assert_eq!(id1_read, id1);
        assert_eq!(reopened_zip.name, format!("{case_name} Edited"));
        assert_eq!(reopened_zip.assemblies.len(), 1);
        assert_eq!(reopened_zip.mechanical.len(), 1);
        assert!(
            reopened_zip
                .extensions
                .contains_key("com.example.multiboard")
        );
        for spec in specs {
            let b = reopened_zip.board(spec.slug).ok_or("reopened board")?;
            assert_eq!(b.project.properties.title, format!("{} v2", spec.title));
            assert_eq!(b.project.board_size_mm()[0], (spec.width_mm + 5) as f64);
        }

        // 2. Save As (brand-new ZIP) + F4 folder save + edit + save twice.
        let copy_zip = dir.path().join(format!("{case_name}-save-as.sparksmith"));
        write_multi_board_project(&copy_zip, &reopened_zip)?;
        assert_eq!(std::fs::read(&copy_zip)?, std::fs::read(&zip_path)?);

        let folder_path = dir.path().join(format!("{case_name}-folder.sparksmith"));
        let fid1 = write_multi_board_project_folder(&folder_path, &reopened_zip)?;
        let (mut folder_multi, fid1_read) = open_multi_board_project(&folder_path)?;
        assert_eq!(fid1_read, fid1);
        for spec in specs {
            let b = folder_multi.board_mut(spec.slug).ok_or("folder board")?;
            b.project.properties.title = format!("{} v3", spec.title);
        }
        let fid2 = save_multi_board_project_folder(&folder_path, &folder_multi, Some(fid1))?;
        let (reopened_folder, fid2_read) = open_multi_board_project(&folder_path)?;
        assert_eq!(fid2_read, fid2);
        for spec in specs {
            let b = reopened_folder.board(spec.slug).ok_or("folder board v3")?;
            assert_eq!(b.project.properties.title, format!("{} v3", spec.title));
        }

        // 3. Multi-board recovery snapshot restores EVERY edited board + active board slug.
        let rec_dir = dir.path().join("recovery");
        {
            let mut store = RecoveryStore::new(&rec_dir)?;
            store.write_multi_board(&reopened_folder, specs[0].slug, Some(&zip_path))?;
        }
        let listing = recovery::list(&rec_dir)?;
        assert_eq!(listing.entries.len(), 1);
        let (rec, _) = recovery::restore_multi_board(&rec_dir, &listing.entries[0].snapshot)?;
        assert_eq!(rec.active_board_id.as_deref(), Some(specs[0].slug));
        assert_eq!(rec.multi.board_ids(), reopened_folder.board_ids());
        for spec in specs {
            assert_eq!(
                rec.multi
                    .board(spec.slug)
                    .ok_or("rec board")?
                    .project
                    .properties
                    .title,
                format!("{} v3", spec.title)
            );
        }

        // 4. Removing a board cleanly prunes `boards/<removed>/` from both ZIP and F4 folder!
        if specs.len() > 1 {
            let removed_slug = specs[1].slug;
            let mut pruned = reopened_folder.clone();
            pruned.board_entries.retain(|b| b.id != removed_slug);
            pruned.boards.remove(removed_slug);

            save_multi_board_project(&zip_path, &pruned, Some(id1))?;
            let zip_entries = read_zip_entries(&zip_path)?;
            let removed_prefix = format!("boards/{removed_slug}/");
            assert!(
                zip_entries.keys().all(|k| !k.starts_with(&removed_prefix)),
                "{case_name}: removed board {removed_slug} must not linger in ZIP"
            );

            save_multi_board_project_folder(&folder_path, &pruned, Some(fid2))?;
            let folder_entries = read_folder_entries(&folder_path)?;
            assert!(
                folder_entries
                    .keys()
                    .all(|k| !k.starts_with(&removed_prefix)),
                "{case_name}: removed board {removed_slug} must not linger in folder"
            );
        }
    }
    Ok(())
}

/// S6 regression: interrupting a multi-board folder save and damaging one staged
/// file MUST refuse the transaction before mutating ANY board (`main` or
/// `sensor`), manifest, assembly, or scheduled delete target — and repairing
/// the staged file commits the multi-board update cleanly.
#[test]
fn s6_interrupted_multi_board_save_with_damaged_staged_file_recovers_all_originals() -> Fallible {
    use sha2::{Digest, Sha256};
    use sparksmith_io::{
        open_multi_board_project, save_multi_board_project_folder, write_multi_board_project_folder,
    };

    let specs = &[
        BoardSpec {
            slug: "main",
            name: "Main",
            title: "Original Main",
            width_mm: 60,
            with_clearance_asset: false,
            with_board_text: true,
        },
        BoardSpec {
            slug: "sensor",
            name: "Sensor",
            title: "Original Sensor",
            width_mm: 30,
            with_clearance_asset: true,
            with_board_text: true,
        },
    ];

    let dir = tempfile::tempdir()?;
    let folder = dir.path().join("s6-multiboard.sparksmith");
    let tree = build_multiboard_tree(specs)?;
    let multi = sparksmith_core::format::decode_multi_board_tree(&tree, LoadMode::Full)?;
    write_multi_board_project_folder(&folder, &multi)?;

    let before_entries = read_folder_entries(&folder)?;
    let main_props_rel = "boards/main/properties.json";
    let sensor_props_rel = "boards/sensor/properties.json";
    let sensor_texts_rel = "boards/sensor/board-texts.jsonl";
    let orig_main_props = std::fs::read(folder.join(main_props_rel))?;
    let orig_sensor_props = std::fs::read(folder.join(sensor_props_rel))?;
    let orig_sensor_texts = std::fs::read(folder.join(sensor_texts_rel))?;

    // Prepare updated payloads for BOTH boards (as an interrupted multi-board save would stage).
    let updated_main_props = String::from_utf8(orig_main_props.clone())?
        .replace("Original Main", "Committed Main")
        .into_bytes();
    let updated_sensor_props = String::from_utf8(orig_sensor_props.clone())?
        .replace("Original Sensor", "Committed Sensor")
        .into_bytes();

    let sha_hex = |bytes: &[u8]| -> String {
        sparksmith_core::ids::ContentHash(Sha256::digest(bytes).into()).to_string()
    };

    let stage_dir = folder.join(".sparksmith-stage");
    std::fs::create_dir_all(&stage_dir)?;
    std::fs::write(stage_dir.join("f000000"), &updated_main_props)?;
    // Corrupt the second board's staged file!
    std::fs::write(stage_dir.join("f000001"), b"CORRUPTED MULTI-BOARD STAGE")?;

    let journal = json!({
        "version": 1,
        "writes": [
            {
                "path": main_props_rel,
                "staged": "f000000",
                "sha256": sha_hex(&updated_main_props),
            },
            {
                "path": sensor_props_rel,
                "staged": "f000001",
                "sha256": sha_hex(&updated_sensor_props),
            }
        ],
        "deletes": [sensor_texts_rel]
    });
    std::fs::write(
        folder.join(sparksmith_io::persistence::folder::JOURNAL_FILE),
        serde_json::to_vec(&journal)?,
    )?;

    // Both open and subsequent save MUST refuse cleanly BEFORE mutating ANY file!
    let open_err = open_multi_board_project(&folder)
        .err()
        .ok_or("expected open_multi_board_project to refuse damaged staged journal")?;
    assert!(
        open_err.to_string().contains("failed integrity check"),
        "unexpected error: {open_err}"
    );
    let save_err = save_multi_board_project_folder(&folder, &multi, None)
        .err()
        .ok_or("expected save_multi_board_project_folder to refuse damaged staged journal")?;
    assert!(
        save_err.to_string().contains("failed integrity check"),
        "unexpected save error: {save_err}"
    );

    // Every single original file across BOTH boards, manifest, assemblies, mechanical,
    // and the scheduled delete target MUST remain 100% untouched!
    assert_eq!(read_folder_entries(&folder)?, before_entries);
    assert_eq!(std::fs::read(folder.join(main_props_rel))?, orig_main_props);
    assert_eq!(
        std::fs::read(folder.join(sensor_props_rel))?,
        orig_sensor_props
    );
    assert_eq!(
        std::fs::read(folder.join(sensor_texts_rel))?,
        orig_sensor_texts
    );

    // Once the damaged staged file is restored to its valid bytes, opening replays
    // the multi-board transaction cleanly and commits BOTH boards atomically.
    std::fs::write(stage_dir.join("f000001"), &updated_sensor_props)?;
    let (replayed, _) = open_multi_board_project(&folder)?;
    assert_eq!(
        replayed
            .board("main")
            .ok_or("main")?
            .project
            .properties
            .title,
        "Committed Main"
    );
    assert_eq!(
        replayed
            .board("sensor")
            .ok_or("sensor")?
            .project
            .properties
            .title,
        "Committed Sensor"
    );
    assert!(!folder.join(sensor_texts_rel).exists());
    Ok(())
}

#[test]
fn empty_manifest_and_unlisted_board_subtrees_refused_across_zip_folder_and_recovery()
-> Fallible<()> {
    let dir = tempfile::tempdir()?;
    let base = Engine::demo()?.to_file();
    let base_tree = sparksmith_core::format::encode_tree(&base)?;

    // Build two invalid trees: (1) empty `boards: []`, (2) unlisted `boards/rogue/`.
    let mut empty_boards = base_tree.clone();
    let mut manifest: serde_json::Value = serde_json::from_slice(
        base_tree
            .get(MANIFEST_PATH)
            .ok_or("missing manifest")?
            .as_slice(),
    )?;
    manifest["boards"] = serde_json::json!([]);
    empty_boards.insert_text(MANIFEST_PATH, serde_json::to_vec_pretty(&manifest)?)?;

    let mut unlisted = base_tree;
    let rogue_tree = encode_tree_with_board_id(&base, "rogue")?;
    for (p, b) in rogue_tree.iter() {
        if p.starts_with("boards/rogue/") {
            unlisted.insert(p, b.clone())?;
        }
    }

    let recovery_meta = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "original_path": null,
        "saved_unix_ms": 1_765_000_000u64,
    }))?;

    for (label, invalid_tree) in [("empty-boards", empty_boards), ("unlisted-board", unlisted)] {
        // 1. ZIP
        let zip_path = dir.path().join(format!("{label}.sparksmith"));
        write_raw_zip(&zip_path, &invalid_tree)?;
        assert!(
            open_project(&zip_path).is_err(),
            "{label}: ZIP open_project must refuse"
        );
        assert!(
            open_multi_board_project(&zip_path).is_err(),
            "{label}: ZIP open_multi_board_project must refuse"
        );

        // 2. Folder
        let folder_path = dir.path().join(format!("{label}-folder.sparksmith"));
        for (rel, bytes) in invalid_tree.iter() {
            let full = folder_path.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&full, bytes.as_slice())?;
        }
        assert!(
            open_project(&folder_path).is_err(),
            "{label}: folder open_project must refuse"
        );
        assert!(
            open_multi_board_project(&folder_path).is_err(),
            "{label}: folder open_multi_board_project must refuse"
        );

        // 3. Recovery snapshot
        let rec_path = dir
            .path()
            .join(format!("session-{label}.sparksmith-recovery"));
        let mut with_recovery = invalid_tree.clone();
        with_recovery.insert_text("recovery.json", recovery_meta.clone())?;
        write_raw_zip(&rec_path, &with_recovery)?;
        assert!(
            sparksmith_io::recovery::read(&rec_path).is_err(),
            "{label}: recovery::read must refuse"
        );
        assert!(
            sparksmith_io::recovery::read_multi_board(&rec_path).is_err(),
            "{label}: recovery::read_multi_board must refuse"
        );
    }
    Ok(())
}

#[test]
fn multi_board_verify_checks_board_two_when_board_one_is_clean() -> Fallible<()> {
    let example_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/opa2333-mcp-1/OPA2333AIDR.sparksmith");
    let generated_board = sparksmith_io::read_project(&example_path)?;
    assert!(
        !generated_board.project.library.generated.is_empty(),
        "example fixture must contain at least one generated part"
    );

    let clean_board = Engine::demo()?.to_file();
    assert!(
        clean_board.project.library.generated.is_empty(),
        "clean board 1 must have no generated parts"
    );

    // Construct a 2-board MultiBoardFile where board 1 ("alpha") has no generated
    // parts and board 2 ("beta") owns the generated part.
    let mut multi = sparksmith_core::format::MultiBoardFile::from_editor_file(clean_board.clone())?;
    multi.board_entries = vec![
        BoardManifestEntry {
            id: "alpha".into(),
            name: "Alpha".into(),
            path: "boards/alpha".into(),
        },
        BoardManifestEntry {
            id: "beta".into(),
            name: "Beta".into(),
            path: "boards/beta".into(),
        },
    ];
    multi.boards.clear();
    multi.boards.insert("alpha".into(), clean_board);
    multi.boards.insert("beta".into(), generated_board.clone());

    // Untampered board 2 verifies cleanly.
    sparksmith_io::generated::verify_multi_board(&multi)?;

    // Case 1: Tamper with a generated footprint on board 2 while board 1 remains clean.
    let mut tampered_expansion = multi.clone();
    let beta = tampered_expansion
        .boards
        .get_mut("beta")
        .ok_or("missing board beta")?;
    let fp = beta
        .project
        .library
        .footprints
        .first_mut()
        .ok_or("missing generated footprint")?;
    let pad = fp.definition.pads.first_mut().ok_or("missing pad")?;
    pad.position.x_nm = Nm::new(pad.position.x_nm.get() + 100_000)?;

    let err = sparksmith_io::generated::verify_multi_board(&tampered_expansion)
        .err()
        .ok_or("board 2 tampered expansion must be rejected")?;
    assert!(
        matches!(
            err,
            sparksmith_io::Error::Document(ref doc)
                if doc.rule() == Some("generated.expansion_changed")
        ),
        "expected generated.expansion_changed error, got: {err:?}"
    );

    // Case 2: Tamper with the embedded WASM generator module bytes on board 2.
    let mut tampered_module = multi;
    let beta = tampered_module
        .boards
        .get_mut("beta")
        .ok_or("missing board beta")?;
    let module_hash = beta.project.library.generated[0].from.module;
    let module_asset = beta
        .project
        .library
        .assets
        .iter_mut()
        .find(|a| a.hash == module_hash)
        .ok_or("missing generator module asset")?;
    module_asset.data =
        sparksmith_core::library::bundle::AssetBytes::new(b"not-valid-wasm".to_vec());

    let err = sparksmith_io::generated::verify_multi_board(&tampered_module)
        .err()
        .ok_or("board 2 tampered WASM module must be rejected")?;
    assert!(
        matches!(
            err,
            sparksmith_io::Error::Document(ref doc)
                if matches!(
                    doc.rule(),
                    Some("generated.module_changed" | "generated.unverified")
                )
        ),
        "expected generated module verification failure, got: {err:?}"
    );
    Ok(())
}

#[test]
fn multi_board_zip_folder_and_recovery_reject_tampered_generated_payload() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    let example_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/opa2333-mcp-1/OPA2333AIDR.sparksmith");
    let gen_board = sparksmith_io::read_project(&example_path)?;
    assert!(!gen_board.project.library.generated.is_empty());

    let mut board_a = gen_board.clone();
    board_a.project.properties.title = "Board Alpha".into();
    let mut board_b = gen_board.clone();
    board_b.project.properties.title = "Board Beta".into();

    let mut multi = sparksmith_core::format::MultiBoardFile::from_editor_file(board_a.clone())?;
    multi.library = gen_board.project.library.clone();
    multi.board_entries = vec![
        BoardManifestEntry {
            id: "alpha".into(),
            name: "Alpha".into(),
            path: "boards/alpha".into(),
        },
        BoardManifestEntry {
            id: "beta".into(),
            name: "Beta".into(),
            path: "boards/beta".into(),
        },
    ];
    multi.boards.clear();
    multi.boards.insert("alpha".into(), board_a);
    multi.boards.insert("beta".into(), board_b);

    // Untampered 2-board ZIP and folder projects open cleanly.
    let valid_zip = dir.path().join("valid-2board.sparksmith");
    sparksmith_io::write_multi_board_project(&valid_zip, &multi)?;
    let (loaded_zip, _) = open_multi_board_project(&valid_zip)?;
    assert_eq!(loaded_zip.boards.len(), 2);

    let valid_folder = dir.path().join("valid-2board-folder.sparksmith");
    sparksmith_io::write_multi_board_project_folder(&valid_folder, &multi)?;
    let (loaded_folder, _) = open_multi_board_project(&valid_folder)?;
    assert_eq!(loaded_folder.boards.len(), 2);

    // Tamper with a generated footprint pad so it still passes structural validation
    // and container asset hashes, but fails WASM generator verification on load.
    let fp = multi
        .library
        .footprints
        .first_mut()
        .ok_or("missing footprint")?;
    let pad = fp.definition.pads.first_mut().ok_or("missing pad")?;
    pad.position.x_nm = Nm::new(pad.position.x_nm.get() + 100_000)?;
    for board in multi.boards.values_mut() {
        board.project.library = multi.library.clone();
    }

    let tampered_tree = sparksmith_core::format::encode_multi_board_tree(&multi)?;

    // 1. Tampered ZIP container must be refused.
    let tampered_zip = dir.path().join("tampered-2board.sparksmith");
    write_raw_zip(&tampered_zip, &tampered_tree)?;
    let zip_err = open_multi_board_project(&tampered_zip)
        .err()
        .ok_or("tampered 2-board ZIP must be rejected")?;
    assert!(
        matches!(
            zip_err,
            sparksmith_io::Error::Document(ref doc)
                if doc.rule() == Some("generated.expansion_changed")
        ),
        "ZIP error: {zip_err:?}"
    );

    // 2. Tampered folder project must be refused.
    let tampered_folder = dir.path().join("tampered-2board-folder.sparksmith");
    for (rel, bytes) in tampered_tree.iter() {
        let full = tampered_folder.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&full, bytes.as_slice())?;
    }
    let folder_err = open_multi_board_project(&tampered_folder)
        .err()
        .ok_or("tampered 2-board folder must be rejected")?;
    assert!(
        matches!(
            folder_err,
            sparksmith_io::Error::Document(ref doc)
                if doc.rule() == Some("generated.expansion_changed")
        ),
        "folder error: {folder_err:?}"
    );

    // 3. Tampered recovery snapshot must be refused.
    let tampered_rec = dir.path().join("tampered-2board.sparksmith-recovery");
    let mut rec_tree = tampered_tree;
    rec_tree.insert_text(
        "recovery.json",
        serde_json::to_vec(&json!({
            "version": 1,
            "original_path": null,
            "saved_unix_ms": 1_765_000_000u64,
        }))?,
    )?;
    write_raw_zip(&tampered_rec, &rec_tree)?;
    let rec_err = recovery::read_multi_board(&tampered_rec)
        .err()
        .ok_or("tampered 2-board recovery must be rejected")?;
    assert!(
        matches!(
            rec_err,
            sparksmith_io::Error::Document(ref doc)
                if doc.rule() == Some("generated.expansion_changed")
        ),
        "recovery error: {rec_err:?}"
    );
    Ok(())
}
