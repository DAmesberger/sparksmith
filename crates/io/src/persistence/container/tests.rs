//! The F3 tree ZIP container round-trips projects with assets above the old
//! 16 MiB file bound, writes byte-identical archives with fixed 1980-01-01
//! timestamps and sorted paths, and refuses legacy `project.json` containers
//! and every malformed, oversized or unknown entry while naming it.
use super::*;
use sparksmith_core::Engine;
use sparksmith_core::library::PackedAsset;
use sparksmith_core::library::bundle::asset_hash;

/// Deterministic, incompressible bytes.
pub(crate) fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

pub(crate) fn packed(bytes: Vec<u8>, media_type: &str) -> PackedAsset {
    PackedAsset {
        hash: asset_hash(&bytes),
        media_type: media_type.into(),
        data: AssetBytes::new(bytes),
    }
}

/// The demo project with `assets` packed, sorted by hash.
pub(crate) fn with_assets(assets: Vec<PackedAsset>) -> Result<EditorFile> {
    let mut file = Engine::demo()?.to_file();
    file.project.library.assets = assets.into();
    file.project.library.assets.sort_by_key(|a| a.hash);
    file.validate()?;
    Ok(file)
}

/// A raw archive of `entries`, written without any of the container's checks.
pub(crate) fn raw_zip(path: &Path, entries: &[(&str, &[u8], CompressionMethod)]) -> Result<()> {
    let mut zip = ZipWriter::new(File::create(path)?);
    for (name, bytes, method) in entries {
        zip.start_file(*name, options(*method)).map_err(malformed)?;
        zip.write_all(bytes)?;
    }
    zip.finish().map_err(malformed)?;
    Ok(())
}

/// Write a `FileSet` plus optional extra raw entries directly as a ZIP.
fn raw_tree_zip(
    path: &Path,
    tree: &FileSet,
    extra: &[(&str, &[u8], CompressionMethod)],
) -> Result<()> {
    let mut entries: Vec<(String, Vec<u8>, CompressionMethod)> = tree
        .iter()
        .map(|(p, b)| {
            (
                p.to_owned(),
                b.as_slice().to_vec(),
                CompressionMethod::Deflated,
            )
        })
        .collect();
    for (name, bytes, method) in extra {
        entries.push(((*name).to_owned(), bytes.to_vec(), *method));
    }
    let refs: Vec<(&str, &[u8], CompressionMethod)> = entries
        .iter()
        .map(|(n, b, m)| (n.as_str(), b.as_slice(), *m))
        .collect();
    raw_zip(path, &refs)
}

fn entry_names(path: &Path) -> Result<Vec<String>> {
    let mut archive = ZipArchive::new(File::open(path)?).map_err(malformed)?;
    let mut names = Vec::new();
    for i in 0..archive.len() {
        names.push(
            archive
                .by_index(i)
                .map_err(malformed)?
                .name()
                .map_err(malformed)?
                .into_owned(),
        );
    }
    Ok(names)
}

fn refusal(result: Result<EditorFile>) -> String {
    match result {
        Ok(_) => "accepted".into(),
        Err(error) => error.to_string(),
    }
}

const D: CompressionMethod = CompressionMethod::Deflated;
const S: CompressionMethod = CompressionMethod::Stored;

#[test]
fn a_project_with_assets_above_the_old_file_bound_round_trips() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("big.sparksmith");
    // 20 MiB of incompressible bytes: more than the whole former 16 MiB
    // project file and more than the former 8 MiB per asset.
    let large = packed(noise(20 * 1024 * 1024, 1), "model/step");
    let small = packed(b"solid body".to_vec(), "model/gltf-binary");
    let file = with_assets(vec![large.clone(), small.clone()])?;
    write_container(&path, &file)?;
    assert_eq!(read_container(&path)?, file);

    let names = entry_names(&path)?;
    // Entries are strictly sorted by path.
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
    assert!(names.contains(&MANIFEST_PATH.to_owned()));
    assert!(names.contains(&asset_name(large.hash)));
    assert!(names.contains(&asset_name(small.hash)));
    assert!(!names.contains(&CONTAINER_DOCUMENT.to_owned()));

    // `library/assets.jsonl` carries hashes and media types, never raw bytes.
    let mut archive = ZipArchive::new(File::open(&path)?).map_err(malformed)?;
    let mut text = String::new();
    archive
        .by_name("library/assets.jsonl")
        .map_err(malformed)?
        .read_to_string(&mut text)?;
    assert!(text.contains(&large.hash.to_string()));
    assert!(text.contains("model/step"));
    assert!(text.len() < 4096, "{}", text.len());
    Ok(())
}

#[test]
fn writes_are_reproducible_sorted_and_use_fixed_1980_timestamps() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (a, b) = (
        dir.path().join("a.sparksmith"),
        dir.path().join("b.sparksmith"),
    );
    let file = with_assets(vec![packed(noise(4096, 2), "model/step")])?;
    write_container(&a, &file)?;
    write_container(&b, &file)?;
    assert_eq!(std::fs::read(&a)?, std::fs::read(&b)?);

    // Every ZIP entry uses fixed 1980-01-01 00:00:00 timestamp and sorted paths.
    let mut archive = ZipArchive::new(File::open(&a)?).map_err(malformed)?;
    let mut names = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(malformed)?;
        let dt = entry
            .last_modified()
            .ok_or_else(|| Error::Invalid("missing zip timestamp".into()))?;
        assert_eq!(
            (
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            ),
            (1980, 1, 1, 0, 0, 0),
            "entry {} had non-deterministic timestamp {dt:?}",
            entry.name().map_err(malformed)?
        );
        names.push(entry.name().map_err(malformed)?.into_owned());
    }
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);

    let plain = Engine::demo()?.to_file();
    write_container(&a, &plain)?;
    assert_eq!(read_container(&a)?, plain);
    Ok(())
}

#[test]
fn missing_mismatched_unreferenced_legacy_and_unknown_entries_are_refused_by_name() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("refused.sparksmith");
    let asset = packed(noise(2048, 3), "model/step");
    let other = packed(noise(2048, 4), "model/step");
    let file = with_assets(vec![asset.clone()])?;
    let tree = format::encode_tree(&file)?;
    let name = asset_name(asset.hash);
    let other_name = asset_name(other.hash);
    let mut corrupt = asset.data.to_vec();
    corrupt[0] ^= 0xFF;

    // 1. Missing asset entry.
    let mut missing_asset = tree.clone();
    missing_asset.remove(&name);
    raw_tree_zip(&path, &missing_asset, &[])?;
    let msg = refusal(read_container(&path));
    assert!(
        msg.to_lowercase()
            .contains(&format!("asset {} is missing", asset.hash)),
        "{msg}"
    );

    // 2. Corrupted asset bytes (hash mismatch).
    raw_tree_zip(&path, &missing_asset, &[(&name, &corrupt, S)])?;
    let msg = refusal(read_container(&path));
    assert!(
        msg.contains(&format!("{name:?} does not match its content hash")),
        "{msg}"
    );

    // 3. Extra unreferenced asset entry.
    raw_tree_zip(&path, &tree, &[(&other_name, &other.data[..], S)])?;
    let msg = refusal(read_container(&path));
    assert!(
        msg.contains(&format!("{other_name:?} is not an asset the project packs")),
        "{msg}"
    );

    // 4. Unknown non-format entry.
    raw_tree_zip(&path, &tree, &[("notes.txt", b"x", D)])?;
    let msg = refusal(read_container(&path));
    assert!(
        msg.contains("\"notes.txt\" is not part of the project format"),
        "{msg}"
    );

    // 5. Recovery entry inside a normal project container.
    raw_tree_zip(&path, &tree, &[(CONTAINER_RECOVERY, b"{}", D)])?;
    let msg = refusal(read_container(&path));
    assert!(
        msg.contains("\"recovery.json\" is not part of the project format"),
        "{msg}"
    );

    // 6. Missing manifest.
    raw_zip(&path, &[(&name, &asset.data[..], D)])?;
    let msg = refusal(read_container(&path));
    assert!(msg.contains("has no sparksmith-project.json"), "{msg}");

    // 7. Legacy project.json container refused cleanly.
    raw_zip(&path, &[(CONTAINER_DOCUMENT, b"{}", D)])?;
    let msg = refusal(read_container(&path));
    assert!(msg.contains("legacy project.json"), "{msg}");

    // 8. Unsupported manifest version.
    let mut newer = tree.clone();
    let manifest_text = std::str::from_utf8(
        tree.get(MANIFEST_PATH)
            .ok_or_else(|| Error::Invalid("manifest".into()))?
            .as_slice(),
    )
    .map_err(|e| Error::Invalid(e.to_string()))?
    .replace(
        &format!("\"version\":{}", format::FILE_VERSION),
        "\"version\":999",
    );
    newer.insert_text(MANIFEST_PATH, manifest_text.into_bytes())?;
    raw_tree_zip(&path, &newer, &[])?;
    let msg = refusal(read_container(&path));
    assert!(msg.contains("format version 999;"), "{msg}");

    // 9. Corrupt JSON in manifest.
    raw_zip(&path, &[(MANIFEST_PATH, b"not json\n", D)])?;
    assert_ne!(refusal(read_container(&path)), "accepted");

    // 10. A directory entry.
    let mut zip = ZipWriter::new(File::create(&path)?);
    zip.add_directory("assets/", options(S))
        .map_err(malformed)?;
    zip.start_file(MANIFEST_PATH, options(D))
        .map_err(malformed)?;
    zip.write_all(b"{}\n")?;
    zip.finish().map_err(malformed)?;
    assert!(refusal(read_container(&path)).contains("is a directory or a link"));

    // 11. Non-ZIP bytes refused as container.format.
    std::fs::write(&path, b"{\"format\":\"sparksmith/project\"}\n")?;
    assert!(refusal(read_container(&path)).contains("container.format"));
    std::fs::write(&path, b"PK")?;
    assert!(refusal(read_container(&path)).contains("container.format"));
    Ok(())
}

#[test]
fn duplicate_entry_names_are_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("dup.sparksmith");
    let a = packed(noise(512, 5), "model/step");
    let b = packed(noise(512, 6), "model/step");
    let file = with_assets(vec![a.clone()])?;
    let tree = format::encode_tree(&file)?;
    let (na, nb) = (asset_name(a.hash), asset_name(b.hash));
    raw_tree_zip(&path, &tree, &[(&nb, &a.data[..], S)])?;
    // Rename the second entry to the first in its local and central headers.
    let mut bytes = std::fs::read(&path)?;
    let (from, to) = (nb.as_bytes(), na.as_bytes());
    let mut replaced = 0;
    let mut i = 0;
    while i + from.len() <= bytes.len() {
        if &bytes[i..i + from.len()] == from {
            bytes[i..i + from.len()].copy_from_slice(to);
            replaced += 1;
        }
        i += 1;
    }
    assert_eq!(replaced, 2);
    std::fs::write(&path, bytes)?;
    let message = refusal(read_container(&path));
    assert!(
        message.contains("names one entry twice") || message.contains("duplicate"),
        "{message}"
    );
    Ok(())
}

#[test]
fn bounds_are_measured_on_decompressed_bytes_and_entry_counts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bounds.sparksmith");
    // A deflate bomb: one byte more of spaces than a document may hold.
    let bomb = vec![b' '; MAX_DOCUMENT_BYTES + 1];
    raw_zip(&path, &[(MANIFEST_PATH, &bomb, D)])?;
    assert!(std::fs::metadata(&path)?.len() < 1024 * 1024);
    assert!(matches!(read_container(&path), Err(Error::TooLarge(_))));

    // More entries than a container holds.
    let names: Vec<String> = (0..=CONTAINER_MAX_ENTRIES)
        .map(|i| asset_name(asset_hash(&i.to_le_bytes())))
        .collect();
    let entries: Vec<(&str, &[u8], CompressionMethod)> =
        names.iter().map(|n| (n.as_str(), &b""[..], S)).collect();
    raw_zip(&path, &entries)?;
    assert!(matches!(read_container(&path), Err(Error::TooLarge(_))));

    // A file larger than a container may be.
    let large = File::create(&path)?;
    large.set_len(CONTAINER_MAX_BYTES + 1)?;
    assert!(matches!(read_container(&path), Err(Error::TooLarge(_))));
    Ok(())
}

#[test]
fn a_corrupted_entry_fails_its_checksum_and_a_failed_write_keeps_the_target() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("crc.sparksmith");
    let asset = packed(noise(4096, 7), "model/step");
    let file = with_assets(vec![asset.clone()])?;
    let mut tree = format::encode_tree(&file)?;
    tree.remove(&asset_name(asset.hash));
    raw_tree_zip(
        &path,
        &tree,
        &[(&asset_name(asset.hash), &asset.data[..], S)],
    )?;
    assert_eq!(read_container(&path)?, file);
    let mut bytes = std::fs::read(&path)?;
    let at = bytes
        .windows(16)
        .position(|w| w == &asset.data[..16])
        .ok_or_else(|| Error::Invalid("stored asset bytes".into()))?;
    bytes[at + 100] ^= 0x55;
    std::fs::write(&path, &bytes)?;
    assert!(read_container(&path).is_err());

    // A mismatched asset is refused before the target is touched.
    let target = dir.path().join("kept.sparksmith");
    write_container(&target, &file)?;
    let original = std::fs::read(&target)?;
    let mut bad = file.clone();
    bad.project.library.assets[0].data.make_mut()[0] ^= 1;
    assert!(write_container(&target, &bad).is_err());
    assert_eq!(std::fs::read(&target)?, original);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 2);
    Ok(())
}

#[test]
fn one_asset_at_the_raised_limit_round_trips_and_one_byte_more_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("limit.sparksmith");
    let limit = sparksmith_core::library::bundle::MAX_ASSET_BYTES;
    let file = with_assets(vec![packed(noise(limit, 8), "model/step")])?;
    write_container(&path, &file)?;
    assert_eq!(read_container(&path)?, file);
    let over = packed(noise(limit + 1, 9), "model/step");
    assert!(with_assets(vec![over.clone()]).is_err());
    let mut forced = Engine::demo()?.to_file();
    forced.project.library.assets = vec![over].into();
    assert!(write_container(&dir.path().join("over.sparksmith"), &forced).is_err());
    assert!(!dir.path().join("over.sparksmith").exists());
    Ok(())
}

#[test]
fn encode_container_bytes_matches_write_container() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("mem.sparksmith");
    let file = with_assets(vec![packed(b"solid body".to_vec(), "model/gltf-binary")])?;
    write_container(&path, &file)?;
    let on_disk = std::fs::read(&path)?;
    let in_memory = encode_container_bytes(&file)?;
    assert_eq!(in_memory, on_disk);
    Ok(())
}

#[test]
fn read_project_bytes_round_trips_and_rejects_invalid_bytes() -> Result<()> {
    let file = with_assets(vec![packed(b"solid body".to_vec(), "model/gltf-binary")])?;
    let bytes = encode_container_bytes(&file)?;
    let decoded = crate::read_project_bytes(&bytes)?;
    assert_eq!(decoded, file);

    assert!(crate::read_project_bytes(b"").is_err());
    assert!(crate::read_project_bytes(b"not a zip archive").is_err());
    let mut corrupted = bytes;
    if let Some(last) = corrupted.last_mut() {
        *last ^= 0xff;
    }
    assert!(crate::read_project_bytes(&corrupted).is_err());
    Ok(())
}

#[test]
fn f3_zip_resave_reuses_unchanged_asset_blobs_deterministically() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("reuse.sparksmith");
    let a1 = packed(noise(64 * 1024, 11), "model/gltf-binary");
    let a2 = packed(noise(32 * 1024, 12), "model/step");
    let mut file = with_assets(vec![a1.clone(), a2.clone()])?;
    write_container(&path, &file)?;

    // Modify board metadata without touching packed assets, then re-save reusing existing ZIP.
    file.project.name = "Blob Reuse Renamed".into();
    let tree = format::encode_tree(&file)?;
    let mut existing = open_verified_archive(File::open(&path)?)?;
    let mut out = std::io::Cursor::new(Vec::new());
    let reused = fill_reusing(
        &mut out,
        &tree,
        format::active_board_prefix(&file),
        None,
        Method::Deflated,
        Some(&mut existing),
    )?;
    assert_eq!(reused, 2, "expected both unchanged assets to be raw-copied");
    assert_eq!(
        out.into_inner(),
        encode_container_bytes(&file)?,
        "blob-reusing ZIP must be byte-for-byte identical to a fresh encode"
    );
    Ok(())
}

#[test]
fn zip_thumbnail_cache_and_forward_compat_loading_work() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("thumb-compat.sparksmith");
    let file = with_assets(vec![packed(noise(2048, 21), "model/gltf-binary")])?;
    write_container(&path, &file)?;
    let digest_before = format::encode_tree(&file)?.digest();

    assert_eq!(crate::read_project_thumbnail(&path)?, None);
    let thumb = ProjectThumbnail {
        metadata_json: br#"{"width":256,"height":256,"revision":"abc"}"#.to_vec(),
        png_bytes: vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3],
    };
    crate::write_project_thumbnail(&path, &thumb)?;
    assert_eq!(crate::read_project_thumbnail(&path)?, Some(thumb.clone()));

    // Project still opens cleanly and FileSet::digest is unchanged by cache/thumbnail.*.
    let reopened = read_container(&path)?;
    assert_eq!(reopened, file);
    let raw = read_raw_tree(File::open(&path)?, Role::Project, Load::Everything)?;
    assert!(raw.tree.get(THUMBNAIL_JSON_PATH).is_some());
    assert!(raw.tree.get(THUMBNAIL_PNG_PATH).is_some());
    assert_eq!(raw.tree.digest(), digest_before);

    // Unified optional sections (`assemblies/*.json`, `mechanical/*.sc`) also load cleanly.
    let mut unified = format::encode_tree(&file)?;
    unified.insert_text("assemblies/main.json", br#"{"version":1}"#.to_vec())?;
    unified.insert_text("mechanical/shell.sc", b"// mechanical shell\n".to_vec())?;
    raw_tree_zip(&path, &unified, &[])?;
    assert_eq!(read_container(&path)?, file);

    // Forward-compatibility loader opens a newer version + extra field + extra file with warnings.
    let mut newer = format::encode_tree(&file)?;
    let manifest_text = std::str::from_utf8(
        newer
            .get(MANIFEST_PATH)
            .ok_or_else(|| Error::Invalid("manifest".into()))?
            .as_slice(),
    )
    .map_err(|e| Error::Invalid(e.to_string()))?
    .replace(
        &format!("\"version\":{}", format::FILE_VERSION),
        "\"version\":999,\"future_flag\":true",
    );
    newer.insert_text(MANIFEST_PATH, manifest_text.into_bytes())?;
    newer.insert_text("future/extra.json", br#"{"hello":1}"#.to_vec())?;
    raw_tree_zip(&path, &newer, &[])?;
    // Strict open refuses it, compat open succeeds with warnings and preserved data.
    assert!(read_container(&path).is_err());
    let decoded = crate::read_project_compat(&path)?;
    assert_eq!(decoded.file, file);
    assert_eq!(decoded.warnings.file_version, 999);
    assert_eq!(decoded.warnings.unknown_files, vec!["future/extra.json"]);
    assert!(decoded.has_preserved_newer());
    assert!(
        decoded
            .preserved
            .extra_files
            .contains_key("future/extra.json")
    );
    assert!(
        decoded
            .preserved
            .extra_manifest_fields
            .contains_key("future_flag")
    );
    Ok(())
}
