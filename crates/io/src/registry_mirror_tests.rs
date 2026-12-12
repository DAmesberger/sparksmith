//! The registry mirror: shards by hash, bundles checked record by record
//! against their shard, refusals that store nothing, and reuse offline.
//! Fixtures are original (the synthetic ExampleCo catalog).
use super::*;
use crate::library_folder::folder_tests::part_bundle;
use crate::library_folder::{create_folder, write_bundle};
use sparksmith_core::catalog::source_catalog;
use sparksmith_hub_contract::documents::{Index as RegistryIndex, ShardInfo};
use sparksmith_hub_contract::limits::MAX_CATALOG_BYTES;
use sparksmith_hub_contract::version::FORMAT;

fn fixture(dir: &Path) -> Result<(Bundle, Shard, Vec<u8>, ContentHash)> {
    let folder = create_folder(&dir.join("folder"), "Registry fixture")?;
    let (bundle, _) = part_bundle(&folder, b"original datasheet bytes", 100)?;
    write_bundle(&folder, &bundle)?;
    let records: Vec<RevisionRecord> = crate::library_folder::read_records(&folder)?
        .into_iter()
        .map(|s| s.record)
        .collect();
    let catalog = source_catalog(folder.manifest.library, &folder.manifest.name, &records)?;
    let shard = Shard {
        format: FORMAT,
        catalog,
        entries: Vec::new(),
    };
    let bytes = serde_json::to_vec(&shard)?;
    let hash = asset_hash(&bytes);
    Ok((bundle, shard, bytes, hash))
}

#[test]
fn host_keys_are_folder_names() -> Result<()> {
    assert_eq!(host_key("http://localhost:8787")?, "localhost_8787");
    assert_eq!(
        host_key("https://Hub.Sparksmith.io/v1")?,
        "hub.sparksmith.io"
    );
    assert!(host_key("ftp://x").is_err());
    assert!(host_key("http://").is_err());
    Ok(())
}

#[test]
fn shards_are_checked_against_their_name_and_marked_online() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_, shard, bytes, hash) = fixture(dir.path())?;
    let mirror = Mirror::open(dir.path(), "http://localhost:8787")?;
    let stored = mirror.store_shard(&bytes, hash)?;
    assert!(!stored.catalog.entries.is_empty());
    assert!(
        stored
            .catalog
            .entries
            .iter()
            .all(|e| e.source == Source::Online(shard.catalog.library))
    );
    assert!(mirror.has_shard(hash));
    // Bytes that do not hash to the name are refused and never stored.
    let other = asset_hash(b"another shard");
    let refused = mirror.store_shard(&bytes, other);
    assert!(matches!(refused, Err(Error::Invalid(ref m)) if m.contains("does not match its hash")));
    assert!(!mirror.has_shard(other));
    Ok(())
}

/// A damaged mirrored shard (its bytes no longer hash to its name) is
/// left out offline, and the next valid download of it replaces it.
#[test]
fn a_valid_download_replaces_a_damaged_shard() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_, _, bytes, hash) = fixture(dir.path())?;
    let mirror = Mirror::open(dir.path(), "http://localhost:8787")?;
    mirror.store_shard(&bytes, hash)?;
    let path = mirror.shard_path(hash);
    let mut damaged = bytes.clone();
    damaged.truncate(bytes.len() / 2);
    std::fs::write(&path, &damaged)?;
    assert!(mirror.shard(hash).is_err(), "the damage is found");
    mirror.store_shard(&bytes, hash)?;
    assert_eq!(std::fs::read(&path)?, bytes);
    assert!(mirror.shard(hash).is_ok());
    // A good copy is kept as it is.
    mirror.store_shard(&bytes, hash)?;
    assert_eq!(std::fs::read(&path)?, bytes);
    Ok(())
}

#[test]
fn a_bundle_whose_record_hash_differs_is_refused_and_nothing_is_stored() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (bundle, shard, _, _) = fixture(dir.path())?;
    let mirror = Mirror::open(dir.path(), "http://localhost:8787")?;
    let mut tampered = bundle.clone();
    let record = tampered
        .records
        .last_mut()
        .ok_or_else(|| Error::Invalid("empty fixture".into()))?;
    record.meta.description.push_str(" (changed in transit)");
    let lineage = record.lineage.to_string();
    let refused = mirror.store_bundle(&tampered, &shard.catalog);
    let message = match refused {
        Err(Error::Invalid(message)) => message,
        other => return Err(Error::Invalid(format!("not refused: {other:?}"))),
    };
    assert!(
        message.contains("does not match its content hash"),
        "{message}"
    );
    assert!(message.contains(&lineage), "{message}");
    assert!(mirror.bundle(bundle.root, &shard.catalog)?.is_none());
    // A record the shard does not list is refused too.
    let mut stranger = bundle.clone();
    if let Some(first) = stranger.records.first_mut() {
        first.revision = Revision(first.revision.0 + 40);
    }
    assert!(verify_bundle(&stranger, stranger.root, &shard.catalog).is_err());
    Ok(())
}

#[test]
fn a_stored_bundle_is_reused_offline_and_a_changed_cache_file_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (bundle, shard, bytes, hash) = fixture(dir.path())?;
    let mirror = Mirror::open(dir.path(), "http://localhost:8787")?;
    mirror.store_index(
        &RegistryIndex {
            format: FORMAT,
            snapshot: "s1".into(),
            shards: vec![ShardInfo {
                library: shard.catalog.library,
                name: shard.catalog.name.clone(),
                sha256: hash,
                entries: shard.catalog.entries.len(),
            }],
        },
        now(),
    )?;
    mirror.store_shard(&bytes, hash)?;
    mirror.store_bundle(&bundle, &shard.catalog)?;
    // A second mirror over the same directory (a later, offline session).
    let offline = Mirror::open(dir.path(), "http://localhost:8787/")?;
    let mut index = offline
        .index()
        .ok_or_else(|| Error::Invalid("missing index".into()))?
        .index;
    assert_eq!(offline.shards(&index, MAX_CATALOG_BYTES)?.len(), 1);
    index.shards.push(index.shards[0].clone());
    let total = 2 * bytes.len() as u64;
    assert_eq!(offline.shards(&index, total)?.len(), 2);
    assert!(
        matches!(offline.shards(&index, total - 1), Err(Error::TooLarge(m)) if m.contains("registry catalog budget"))
    );
    let again = offline
        .bundle(bundle.root, &shard.catalog)?
        .ok_or_else(|| Error::Invalid("not mirrored".into()))?;
    assert_eq!(again, bundle);
    // Records are kept once by content hash.
    let first = bundle
        .records
        .first()
        .ok_or_else(|| Error::Invalid("empty fixture".into()))?;
    let path = offline.record_path(content_hash(first)?);
    assert!(path.is_file());
    let mut changed: RevisionRecord = serde_json::from_slice(&std::fs::read(&path)?)?;
    changed.meta.name.push('!');
    std::fs::write(&path, serde_json::to_vec(&changed)?)?;
    assert!(offline.bundle(bundle.root, &shard.catalog).is_err());
    Ok(())
}

#[test]
fn offline_indexes_belong_to_the_exact_registry_origin() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let open = |url: &str| Mirror::open(dir.path(), url);
    let https = open("https://Parts.Example/")?;
    let index = RegistryIndex {
        format: FORMAT,
        snapshot: "private snapshot".into(),
        shards: vec![],
    };
    https.store_index(&index, 1)?;
    assert_eq!(
        open("https://parts.example:443")?.index().map(|m| m.index),
        Some(index)
    );
    for url in [
        "http://parts.example",
        "http://parts.example:443",
        "https://parts.example:8443",
    ] {
        let other = open(url)?;
        assert_ne!(other.root(), https.root());
        assert!(other.index().is_none());
        std::fs::create_dir_all(other.root())?;
        std::fs::copy(
            https.root().join("index.json"),
            other.root().join("index.json"),
        )?;
        assert!(
            other.index().is_none(),
            "misfiled index from another origin"
        );
    }
    assert_eq!(
        open("http://[::1]")?.root(),
        open("http://[0:0:0:0:0:0:0:1]:80")?.root()
    );
    Ok(())
}

/// The account's private parts live in a mirror of their own beside the
/// public one, and removing it leaves the public catalog alone.
#[test]
fn the_private_mirror_is_kept_apart_and_removed_whole() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (bundle, _, bytes, hash) = fixture(dir.path())?;
    let mirror = Mirror::open(dir.path(), "http://localhost:8787")?;
    mirror.store_shard(&bytes, hash)?;
    let private = mirror.private();
    assert_eq!(private.root(), mirror.root().join("private"));
    let shard = private.store_shard(&bytes, hash)?;
    private.store_bundle(&bundle, &shard.catalog)?;
    assert!(private.bundle(bundle.root, &shard.catalog)?.is_some());
    assert!(private.remove()?);
    assert!(!private.root().exists());
    assert!(!private.remove()?, "nothing left to remove");
    assert!(mirror.has_shard(hash), "the public catalog stays");
    Ok(())
}

/// A registry is one library, named the same on every computer by the
/// contract: the same host gives the same id, another port another.
#[test]
fn a_registry_library_follows_its_host() -> Result<()> {
    let one = registry_library("https://Parts.Example/")?;
    assert_eq!(registry_library("https://parts.example:443")?, one);
    assert_eq!(
        Some(one),
        sparksmith_hub_contract::library::registry_library("https://parts.example")
    );
    assert_ne!(registry_library("https://parts.example:8443")?, one);
    assert!(registry_library("ftp://parts.example").is_err());
    Ok(())
}

/// Hub-fetched WASM generator bundles are verified against the expected
/// manifest SHA-256 and every module/part SHA-256 before being mirrored under
/// `<cache>/registry/origins/<origin-digest>/generators/<name>/`.
#[test]
fn hub_generator_bundles_are_verified_by_sha256_and_mirrored() -> Result<()> {
    use crate::generator_bundle::{FORMAT, Manifest, ManifestFile, ManifestPart};
    use sparksmith_hub_contract::documents::GeneratorBundleReply;
    use sparksmith_hub_contract::hash::base64_encode;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir()?;
    let mirror = Mirror::open(dir.path(), "https://hub.sparksmith.io")?;
    let module_bytes = b"\0asm\x01\x00\x00\x00";
    let part_bytes = br#"{"solidcraft":1}"#;
    let manifest = Manifest {
        format: FORMAT,
        name: "usb-c-receptacle".into(),
        version: Some("1.0.0".into()),
        module: ManifestFile {
            file: "usb-c-receptacle.wasm".into(),
            sha256: asset_hash(module_bytes),
        },
        parts: vec![ManifestPart {
            file: "parts/shell.solidcraft".into(),
            sha256: asset_hash(part_bytes),
            title: "USB-C Shell".into(),
            licence: "MIT".into(),
            provenance: "Original.".into(),
        }],
    };
    let manifest_json = serde_json::to_string(&manifest)?;
    let manifest_sha = asset_hash(manifest_json.as_bytes());
    let reply = GeneratorBundleReply {
        format: sparksmith_hub_contract::version::FORMAT,
        manifest_json: manifest_json.clone(),
        manifest_sha256: manifest_sha,
        module_b64: base64_encode(module_bytes),
        parts_b64: BTreeMap::from([("parts/shell.solidcraft".into(), base64_encode(part_bytes))]),
    };

    // Valid bundle stores and reads back cleanly.
    let stored = mirror.store_generator_bundle_reply(&reply)?;
    assert_eq!(stored.hash, manifest_sha);
    assert_eq!(stored.module, module_bytes);
    assert_eq!(
        mirror.generator_bundles()?,
        vec!["usb-c-receptacle".to_string()]
    );
    assert_eq!(mirror.generator_bundle("usb-c-receptacle")?, stored);

    // Tampered manifest SHA-256 is refused and nothing is written.
    let mut bad_sha = reply.clone();
    bad_sha.manifest_sha256 = asset_hash(b"wrong");
    assert!(mirror.store_generator_bundle_reply(&bad_sha).is_err());

    // Tampered module bytes are refused.
    let mut bad_mod = reply.clone();
    bad_mod.module_b64 = base64_encode(b"\0asm-tampered");
    assert!(mirror.store_generator_bundle_reply(&bad_mod).is_err());

    // Path traversal inside manifest is refused.
    let mut bad_manifest = manifest;
    bad_manifest.module.file = "../escape.wasm".into();
    let bad_manifest_json = serde_json::to_string(&bad_manifest)?;
    let bad_path = GeneratorBundleReply {
        format: sparksmith_hub_contract::version::FORMAT,
        manifest_sha256: asset_hash(bad_manifest_json.as_bytes()),
        manifest_json: bad_manifest_json,
        module_b64: base64_encode(module_bytes),
        parts_b64: BTreeMap::from([("parts/shell.solidcraft".into(), base64_encode(part_bytes))]),
    };
    assert!(mirror.store_generator_bundle_reply(&bad_path).is_err());
    Ok(())
}
