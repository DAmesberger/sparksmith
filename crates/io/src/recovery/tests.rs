use super::*;
use sparksmith_core::Engine;

/// The store's file, which its first snapshot reserved.
fn own(store: &RecoveryStore) -> Result<&Path> {
    store
        .path()
        .ok_or_else(|| Error::Invalid("no snapshot written".into()))
}

fn listed(directory: &Path, path: &Path) -> Result<Snapshot> {
    list(directory)?
        .entries
        .into_iter()
        .find(|e| e.snapshot.path().file_name() == path.file_name())
        .map(|e| e.snapshot)
        .ok_or_else(|| Error::Invalid("snapshot not listed".into()))
}

/// A session that never wrote a snapshot leaves no file at all, so one
/// that ends without cleaning up (a crash, a kill) leaves nothing empty.
#[test]
fn a_session_without_a_snapshot_leaves_no_file() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut store = RecoveryStore::new(directory.path())?;
    assert!(store.path().is_none());
    store.remove_own()?;
    drop(store);
    assert_eq!(std::fs::read_dir(directory.path())?.count(), 0);
    Ok(())
}

#[test]
fn independent_sessions_survive_drop_and_restore_project_plus_unfinished_draft() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let original = directory.path().join("original.sparksmith");
    std::fs::write(&original, b"original is never overwritten by recovery")?;
    let mut engine = Engine::demo()?;
    let plain = engine.to_file();
    crate::persistence::tests::unfinished(&mut engine)?;
    let document = engine.to_file();
    let mut first = RecoveryStore::new(directory.path())?;
    let mut second = RecoveryStore::new(directory.path())?;
    first.write(&document, Some(&original))?;
    second.write(&plain, None)?;
    assert_ne!(first.path(), second.path());
    let path = own(&first)?.to_path_buf();
    let second_path = own(&second)?.to_owned();
    drop(first);
    drop(second);
    let entries = list(directory.path())?.entries;
    assert_eq!(entries.len(), 2);
    let record = read(&path)?;
    assert_eq!(record.document, document);
    assert_eq!(record.original_path, Some(original.clone()));
    let mut recovered = Engine::default();
    recovered.replace_document(record.document)?;
    assert_eq!(recovered.to_file(), document);
    assert_eq!(
        std::fs::read(&original)?,
        b"original is never overwritten by recovery"
    );
    remove_entry(directory.path(), &listed(directory.path(), &second_path)?)?;
    assert_eq!(list(directory.path())?.entries.len(), 1);
    remove_entry(directory.path(), &listed(directory.path(), &path)?)?;
    assert!(list(directory.path())?.entries.is_empty());
    Ok(())
}

/// Snapshots stay owner-only, first write and every later one, even when
/// the session file was made wider meanwhile.
#[cfg(unix)]
#[test]
fn snapshots_stay_owner_only() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| -> Result<u32> { Ok(std::fs::metadata(p)?.permissions().mode() & 0o777) };
    let directory = tempfile::tempdir()?;
    let mut store = RecoveryStore::new(directory.path())?;
    store.write(&Engine::demo()?.to_file(), None)?;
    assert_eq!(mode(own(&store)?)?, 0o600);
    std::fs::set_permissions(own(&store)?, std::fs::Permissions::from_mode(0o644))?;
    store.write(&Engine::demo()?.to_file(), None)?;
    assert_eq!(mode(own(&store)?)?, 0o600);
    Ok(())
}

#[test]
fn invalid_recovery_write_preserves_previous_valid_snapshot() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut store = RecoveryStore::new(directory.path())?;
    let file = Engine::demo()?.to_file();
    store.write(&file, None)?;
    let before = std::fs::read(own(&store)?)?;
    let mut invalid = file;
    invalid.version = 999;
    assert!(store.write(&invalid, None).is_err());
    assert_eq!(std::fs::read(own(&store)?)?, before);
    store.remove_own()?;
    store.remove_own()?;
    store.write(&Engine::demo()?.to_file(), None)?;
    drop(store);
    assert_eq!(list(directory.path())?.entries.len(), 1);
    Ok(())
}

#[test]
fn corrupted_or_newer_records_do_not_hide_other_recoveries() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut valid = RecoveryStore::new(directory.path())?;
    valid.write(&Engine::demo()?.to_file(), None)?;
    drop(valid);
    let broken = directory.path().join("session-broken.sparksmith-recovery");
    std::fs::write(&broken, b"broken")?;
    let newer = directory.path().join("session-newer.sparksmith-recovery");
    let meta = RecoveryMeta {
        version: 999,
        original_path: None,
        saved_unix_ms: 1,
        active_board_id: None,
    };
    container::write(
        &newer,
        &Engine::demo()?.to_file(),
        Some(&serde_json::to_vec(&meta)?),
        Method::Stored,
    )?;
    let entries = list(directory.path())?.entries;
    assert_eq!(entries.len(), 3);
    assert_eq!(entries.iter().filter(|e| e.error.is_some()).count(), 2);
    // Unreadable sessions are named in the user's words and dated by
    // their file, so two of them never list as identical rows.
    for entry in entries.iter().filter(|e| e.error.is_some()) {
        assert_eq!(entry.project_name, UNREADABLE);
        assert!(entry.saved_unix_ms > 0);
    }
    assert!(read(&newer).is_err());
    remove_entry(directory.path(), &listed(directory.path(), &broken)?)?;
    assert_eq!(list(directory.path())?.entries.len(), 2);
    Ok(())
}

#[test]
fn discard_is_limited_to_direct_regular_session_files() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let other = outside.path().join("session-outside.sparksmith-recovery");
    std::fs::write(&other, b"preserve")?;
    let mut chosen = listed(outside.path(), &other)?;
    assert!(remove_entry(directory.path(), &chosen).is_err());
    let ordinary = directory.path().join("project.sparksmith");
    std::fs::write(&ordinary, b"preserve")?;
    chosen.path = ordinary.clone();
    assert!(remove_entry(directory.path(), &chosen).is_err());
    assert!(other.exists());
    assert!(ordinary.exists());
    #[cfg(unix)]
    {
        let link = directory.path().join("session-link.sparksmith-recovery");
        std::os::unix::fs::symlink(&other, &link)?;
        chosen.path = link.clone();
        assert!(remove_entry(directory.path(), &chosen).is_err());
        assert!(read(&link).is_err());
        assert!(list(directory.path())?.entries.is_empty());
        assert!(other.exists());
    }
    Ok(())
}

/// Recovery snapshots are containers: assets survive a restore, a listing
/// reads only the document and metadata, and a damaged asset is refused at
/// restore while the listing still shows the snapshot.
#[test]
fn snapshots_carry_assets_in_the_container_and_listing_skips_them() -> Result<()> {
    use crate::persistence::container::tests::{noise, packed, with_assets};
    let directory = tempfile::tempdir()?;
    let mut store = RecoveryStore::new(directory.path())?;
    let asset = packed(noise(3 * 1024 * 1024, 11), "model/step");
    let document = with_assets(vec![asset.clone()])?;
    store.write(&document, None)?;
    let owned_path = own(&store)?.to_owned();
    let path = owned_path.as_path();
    drop(store);
    assert_eq!(read(path)?.document, document);
    let entries = list(directory.path())?.entries;
    assert_eq!(entries.len(), 1);
    assert!(entries[0].error.is_none());

    // Damage the stored asset bytes in place.
    let mut bytes = std::fs::read(path)?;
    let at = bytes
        .windows(32)
        .position(|w| w == &asset.data[..32])
        .ok_or_else(|| Error::Invalid("stored asset bytes".into()))?;
    bytes[at + 1000] ^= 0x5A;
    std::fs::write(path, &bytes)?;
    assert!(read(path).is_err());
    let entries = list(directory.path())?.entries;
    assert_eq!(entries.len(), 1);
    assert!(entries[0].error.is_none());

    // A plain project container is not a recovery snapshot.
    let project = directory.path().join("session-project.sparksmith-recovery");
    crate::persistence::container::write_container(&project, &document)?;
    let refused = read(&project)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(refused.contains("has no recovery.json"), "{refused}");
    Ok(())
}

/// Past the read limit the newest sessions are still listed and the
/// older ones are named, so they can be discarded; the listing never fails
/// as a whole because one session too many is left over.
#[test]
fn sessions_past_the_limit_are_named_for_discard_not_fatal() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut store = RecoveryStore::new(directory.path())?;
    store.write(&Engine::demo()?.to_file(), None)?;
    let first = own(&store)?.to_path_buf();
    let base = std::time::SystemTime::now() - std::time::Duration::from_secs(100_000);
    let mut paths = Vec::new();
    for n in 0..MAX_ENTRIES + 2 {
        let path = directory.path().join(format!("session-n{n:04}{SUFFIX}"));
        std::fs::copy(&first, &path)?;
        let time = base + std::time::Duration::from_secs(n as u64 * 10);
        std::fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(time)?;
        paths.push(path);
    }
    store.remove_own()?;
    let listing = list(directory.path())?;
    assert_eq!(listing.entries.len(), MAX_ENTRIES);
    assert_eq!(
        listing.older.iter().map(Snapshot::path).collect::<Vec<_>>(),
        [paths[1].as_path(), paths[0].as_path()]
    );
    assert!(
        listing
            .entries
            .iter()
            .all(|e| !listing.older.contains(&e.snapshot))
    );
    for path in &listing.older {
        remove_entry(directory.path(), path)?;
    }
    let again = list(directory.path())?;
    assert_eq!(again.entries.len(), MAX_ENTRIES);
    assert!(again.older.is_empty());
    Ok(())
}

/// Two editors sharing a recovery directory keep independent leases. A new
/// editor can only restore work after its writer has stopped.
#[test]
fn two_recovery_clients_leave_live_projects_with_their_writers() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut board_a = Engine::demo()?.to_file();
    let mut board_b = board_a.clone();
    board_a.project.name = "First project".into();
    board_b.project.name = "Second project".into();
    let mut first = RecoveryStore::new(directory.path())?;
    first.write(&board_a, None)?;
    let mut second = RecoveryStore::new(directory.path())?;
    assert!(list(directory.path())?.entries.is_empty());
    second.write(&board_b, None)?;
    // Even a client handed a path and current file metadata cannot bypass
    // the owner's lock.
    let live_path = own(&first)?.to_owned();
    let live = Snapshot::observe(live_path.clone(), &regular(&live_path)?, vec![])?;
    for refusal in [
        restore(directory.path(), &live).err(),
        remove_entry(directory.path(), &live).err(),
    ] {
        assert!(refusal.is_some_and(|e| e.to_string().contains("Another editor")));
    }
    board_a.project.name = "First project revised".into();
    first.write(&board_a, None)?;
    assert!(list(directory.path())?.entries.is_empty());

    drop(first);
    let candidates = list(directory.path())?;
    assert_eq!(candidates.entries.len(), 1);
    let candidate = &candidates.entries[0].snapshot;
    let (record, restored) = restore(directory.path(), candidate)?;
    assert_eq!(record.document, board_a);
    remove_entry(directory.path(), &restored)?;
    assert!(list(directory.path())?.entries.is_empty());
    drop(second);
    let candidates = list(directory.path())?;
    assert_eq!(candidates.entries.len(), 1);
    assert_eq!(
        restore(directory.path(), &candidates.entries[0].snapshot)?
            .0
            .document,
        board_b
    );
    Ok(())
}

/// A listing, a restored copy awaiting cleanup, and an explicit discard
/// must all refer to the same version, even if the path is reused.
#[test]
fn a_replaced_snapshot_survives_a_stale_restore_and_cleanup() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let first = Engine::demo()?.to_file();
    let mut second = first.clone();
    second.project.name = "Second project".into();
    let mut writer = RecoveryStore::new(directory.path())?;
    writer.write(&first, None)?;
    let path = own(&writer)?.to_owned();
    drop(writer);
    let entry = list(directory.path())?.entries.remove(0);
    let (record, restored) = restore(directory.path(), &entry.snapshot)?;
    assert_eq!(record.document, first);

    let mut other = RecoveryStore::new(directory.path())?;
    other.write(&second, None)?;
    // Preserve the listed time as well: a timestamp alone does not identify
    // the project the person selected.
    let source_time = std::fs::metadata(&path)?.modified()?;
    std::fs::copy(own(&other)?, &path)?;
    File::options()
        .write(true)
        .open(&path)?
        .set_modified(source_time)?;
    assert!(restore(directory.path(), &entry.snapshot).is_err());
    assert!(remove_entry(directory.path(), &entry.snapshot).is_err());
    assert!(remove_entry(directory.path(), &restored).is_err());
    let current = list(directory.path())?.entries.remove(0);
    let (record, restored) = restore(directory.path(), &current.snapshot)?;
    assert_eq!(record.document, second);
    remove_entry(directory.path(), &restored)?;
    assert!(own(&other)?.is_file());
    Ok(())
}
