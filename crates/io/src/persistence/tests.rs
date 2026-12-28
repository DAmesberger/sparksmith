use super::*;
use sparksmith_core::{
    DefinitionKind, Engine, InstanceCommand, LibraryCommand, Operation,
    library::{Definition, DefinitionMeta},
};

/// An empty component draft and the demo binding draft emptied of mappings.
pub(crate) fn unfinished(engine: &mut Engine) -> Result<()> {
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta::default(),
            definition: Definition::empty(DefinitionKind::Component),
        }),
    )?;
    let mut binding = engine
        .drafts()
        .items
        .iter()
        .find(|d| d.definition.kind() == DefinitionKind::Binding)
        .cloned()
        .ok_or_else(|| Error::Invalid("demo binding draft".into()))?;
    if let Definition::Binding(b) = &mut binding.definition {
        b.mappings.clear();
    }
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![sparksmith_core::library::DraftEdit {
                id: binding.id,
                meta: binding.meta,
                definition: binding.definition,
            }],
        }),
    )?;
    Ok(())
}

#[test]
fn saved_project_reopens_offline_with_exact_revisions_and_drafts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("offline.sparksmith");
    let mut engine = Engine::demo()?;
    unfinished(&mut engine)?;
    write_project(&path, &engine.to_file())?;
    let reopened = Engine::from_file(read_project(&path)?)?;
    assert_eq!(reopened.to_file(), engine.to_file());
    assert!(!reopened.can_undo());
    Ok(())
}

/// The golden project (`tests/fixtures/format/demo.sparksmith`: the demo
/// design, its library and open drafts, at [`format::FILE_VERSION`]) opens
/// and saves byte for byte. A stored-type change regenerates it.
#[test]
fn the_golden_project_opens_and_saves_byte_for_byte() -> Result<()> {
    let golden =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format/demo.sparksmith");
    if std::env::var_os("SPARKSMITH_BLESS").is_some() {
        write_project(&golden, &Engine::demo()?.to_file())?;
    }
    let file = read_project(&golden)?;
    assert_eq!(file.version, format::FILE_VERSION);
    Engine::from_file(file.clone())?;
    let dir = tempfile::tempdir()?;
    let saved = dir.path().join("saved.sparksmith");
    write_project(&saved, &file)?;
    assert_eq!(std::fs::read(&saved)?, std::fs::read(&golden)?);
    Ok(())
}

/// Only a `.sparksmith` file name, in any letter case, is a project.
#[test]
fn other_extensions_are_refused() {
    let dir = Path::new("/nonexistent");
    for refused in ["board.json", "board.pcbcraft", "board"] {
        assert!(read_project(&dir.join(refused)).is_err(), "{refused}");
        assert!(check_project_path(&dir.join(refused)).is_err(), "{refused}");
    }
    assert!(check_project_path(&dir.join("board.sparksmith")).is_ok());
}

/// A name the platform recognises as a project (any letter case, as
/// Finder matches it) is one persistence opens and saves: one predicate.
#[test]
fn an_upper_case_extension_opens_and_saves() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("BOARD.SPARKSMITH");
    assert!(sparksmith_core::format::is_project_path(&path));
    let file = Engine::demo()?.to_file();
    write_project(&path, &file)?;
    assert_eq!(read_project(&path)?, file);
    Ok(())
}

#[test]
fn invalid_files_are_refused_without_side_effects() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bad.sparksmith");
    let mut engine = Engine::demo()?;
    let r1 = engine.project().instances[0].id;
    engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::SetDesignator {
            instance: r1,
            designator: "R10".into(),
        }),
    )?;
    let before = engine.to_file();
    let mut newer = serde_json::to_value(&before)?;
    newer["version"] = serde_json::json!(999);
    for bytes in [b"not json".to_vec(), serde_json::to_vec(&newer)?] {
        std::fs::write(&path, bytes)?;
        assert!(read_project(&path).is_err());
    }
    // A container whose manifest is of a newer version.
    let tree = format::encode_tree(&before)?;
    let newer_manifest = std::str::from_utf8(
        tree.get(format::MANIFEST_PATH)
            .ok_or_else(|| Error::Invalid("manifest".into()))?
            .as_slice(),
    )
    .map_err(|e| Error::Invalid(e.to_string()))?
    .replace(
        &format!("\"version\":{}", format::FILE_VERSION),
        "\"version\":999",
    );
    container::tests::raw_zip(
        &path,
        &[(
            format::MANIFEST_PATH,
            newer_manifest.as_bytes(),
            zip::CompressionMethod::Deflated,
        )],
    )?;
    assert!(matches!(
        read_project(&path),
        Err(Error::Document(sparksmith_core::Error::Unsupported(_)))
    ));
    let large = std::fs::File::create(&path)?;
    large.set_len(format::CONTAINER_MAX_BYTES + 1)?;
    assert!(matches!(read_project(&path), Err(Error::TooLarge(_))));
    assert!(read_project(&dir.path().join("wrong.json")).is_err());
    assert_eq!(engine.to_file(), before);
    Ok(())
}

/// Both writers opened the original before the first rename. The second
/// writer must retry with the named file before it compares content hashes.
#[cfg(any(windows, unix))]
#[test]
fn a_writer_holding_the_original_handle_detects_the_other_writers_rename() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("shared.sparksmith");
    let original = Engine::demo()?.to_file();
    let disk = save_project(&path, &original, None)?;
    let first = File::open(&path)?;
    let second = File::open(&path)?;
    assert!(still_at(&first, &path)? && still_at(&second, &path)?);
    let mut edited = original.clone();
    edited.project.name = "First writer".into();
    save_project(&path, &edited, Some(disk))?;
    second.lock()?;
    assert!(!still_at(&second, &path)?);
    drop(second);
    let Err(Error::Conflict(conflict)) = save_project(&path, &original, Some(disk)) else {
        return Err(Error::Invalid("expected a preserved conflict copy".into()));
    };
    assert_eq!(read_project(&path)?, edited);
    assert_eq!(read_project(&conflict.kept)?, original);
    Ok(())
}

/// GUI run 2, R2-G3: a file another program has locked is refused at once,
/// as it was, with this version in the document's copy; the next save after
/// the lock goes through and removes the copy.
#[cfg(unix)]
#[test]
fn a_locked_file_is_refused_at_once_and_this_version_is_kept() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.sparksmith");
    let refuse = WriteProtected::Refuse;
    let saved = save_document(&path, Engine::demo()?.document(), None, "", None, refuse)?;
    let before = std::fs::read(&path)?;
    let holder = File::open(&path)?;
    holder.lock()?;
    let identity = Some(saved.identity);
    let refused = save_document(&path, &saved.document, identity, "", None, refuse);
    let Err(Error::InUse(in_use)) = refused else {
        return Err(Error::Invalid(format!("{refused:?}")));
    };
    assert!(in_use.to_string().contains(HELD), "{in_use}");
    assert_eq!(std::fs::read(&path)?, before);
    let copy = in_use.copy.ok_or(Error::Invalid("a copy".into()))?;
    assert_eq!(
        read_project(&copy.path)?,
        format::EditorFile::from_document(&saved.document)
    );
    drop(holder);
    let saved = save_document(&path, &saved.document, identity, "", Some(&copy), refuse)?;
    assert_eq!(open_project(&path)?.1, saved.identity);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

/// GUI check 2, N2: a write-protected file is not replaced, through a link
/// neither, whether it was opened or only named; told to, a save replaces
/// it and it stays write-protected.
#[test]
fn a_write_protected_file_is_replaced_only_when_told() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.sparksmith");
    let file = Engine::demo()?.to_file();
    let opened = save_project(&path, &file, None)?;
    let mut protected = std::fs::metadata(&path)?.permissions();
    protected.set_readonly(true);
    std::fs::set_permissions(&path, protected.clone())?;
    let before = std::fs::read(&path)?;
    // By its own name, and where links are made freely, through one.
    #[cfg(unix)]
    let named = {
        let link = dir.path().join("link.sparksmith");
        std::os::unix::fs::symlink(&path, &link)?;
        vec![path.clone(), link]
    };
    #[cfg(not(unix))]
    let named = vec![path.clone()];
    let mut edited = file.clone();
    edited.project.name = "Edited".into();
    for path in &named {
        for expected in [None, Some(opened)] {
            let refused = save_project(path, &edited, expected);
            assert!(
                matches!(refused, Err(Error::WriteProtected(_))),
                "{refused:?}"
            );
        }
    }
    assert_eq!(std::fs::read(&path)?, before);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), named.len());

    let saved = save_document(
        &path,
        Engine::profiled()?.document(),
        Some(opened),
        "",
        None,
        WriteProtected::Replace,
    )?;
    assert_eq!(open_project(&path)?.1, saved.identity);
    assert_eq!(std::fs::metadata(&path)?.permissions(), protected);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), named.len());
    // So Windows can remove the folder.
    let mut writable = protected;
    #[allow(clippy::permissions_set_readonly_false)]
    writable.set_readonly(false);
    std::fs::set_permissions(&path, writable)?;
    Ok(())
}

#[test]
fn failed_saves_preserve_existing_target_and_leave_no_temporary_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let engine = Engine::demo()?;
    let valid = engine.to_file();
    let path = dir.path().join("existing.sparksmith");
    write_project(&path, &valid)?;
    let original = std::fs::read(&path)?;
    let mut invalid = valid.clone();
    invalid.project.name = String::new();
    assert!(write_project(&path, &invalid).is_err());
    assert!(atomic_write(&path, &vec![b' '; MAX_FILE_BYTES + 1]).is_err());
    assert_eq!(std::fs::read(&path)?, original);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);

    let occupied = dir.path().join("occupied.sparksmith");
    std::fs::create_dir(&occupied)?;
    std::fs::write(occupied.join("sentinel"), b"preserve")?;
    assert!(write_project(&occupied, &valid).is_err());
    assert_eq!(std::fs::read(occupied.join("sentinel"))?, b"preserve");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 2);
    Ok(())
}

#[test]
fn atomic_create_never_replaces_an_existing_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("pins.h");
    atomic_create(&path, b"first")?;
    assert_eq!(std::fs::read(&path)?, b"first");
    let again = atomic_create(&path, b"second");
    assert!(
        matches!(&again, Err(crate::Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists),
        "{again:?}"
    );
    assert_eq!(std::fs::read(&path)?, b"first");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[cfg(unix)]
fn mode(path: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
}

/// A new file gets the permissions any program's new file gets (0666 less
/// the umask, as `File::create` in the same folder), not tempfile's 0600.
#[cfg(unix)]
#[test]
fn a_new_file_gets_the_usual_permissions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let reference = dir.path().join("reference.txt");
    std::fs::File::create(&reference)?;
    let written = dir.path().join("written.txt");
    atomic_write(&written, b"new")?;
    let created = dir.path().join("created.txt");
    atomic_create(&created, b"new")?;
    let project = dir.path().join("board.sparksmith");
    write_project(&project, &Engine::demo()?.to_file())?;
    assert_eq!(mode(&written)?, mode(&reference)?);
    assert_eq!(mode(&created)?, mode(&reference)?);
    assert_eq!(mode(&project)?, mode(&reference)?);
    Ok(())
}

/// Replacing a file keeps its permissions, wider or narrower than usual.
#[cfg(unix)]
#[test]
fn a_replaced_file_keeps_its_permissions() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    for kept in [0o640, 0o664, 0o600] {
        let path = dir.path().join(format!("board-{kept:o}.sparksmith"));
        write_project(&path, &Engine::demo()?.to_file())?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(kept))?;
        write_project(&path, &Engine::demo()?.to_file())?;
        assert_eq!(mode(&path)?, kept);
        atomic_write(&path, b"plain")?;
        assert_eq!(mode(&path)?, kept);
    }
    Ok(())
}

/// E2E run 6, finding 4: a folder the system will not let us open for its
/// sync (here: one that may be written but not read, as macOS answers in
/// Documents) does not fail the save. The file was synced and is in place,
/// so a project save succeeds and reads back.
#[cfg(unix)]
#[test]
fn a_folder_that_refuses_its_sync_still_saves() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let folder = dir.path().join("out");
    std::fs::create_dir(&folder)?;
    let path = folder.join("board.sparksmith");
    let file = Engine::demo()?.to_file();
    write_project(&path, &file)?;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o300))?;
    let refused = std::fs::File::open(&folder).is_err();
    let result = write_project(&path, &file);
    let plain = atomic_write(&folder.join("note.txt"), b"new");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))?;
    // A privileged user opens it anyway; the save succeeds either way.
    assert!(refused || std::fs::File::open(&folder).is_ok());
    result?;
    plain?;
    assert_eq!(read_project(&path)?.project, file.project);
    assert_eq!(std::fs::read(folder.join("note.txt"))?, b"new");
    Ok(())
}

/// Which folder-sync failures mean "not offered here" (no notice) and
/// which still say the file was written but its folder is unsynced.
#[cfg(unix)]
#[test]
fn only_a_sync_the_system_does_not_offer_is_quiet() {
    use std::io::{Error as IoError, ErrorKind};
    for kind in [
        ErrorKind::PermissionDenied,
        ErrorKind::Unsupported,
        ErrorKind::InvalidInput,
    ] {
        assert!(super::sync_not_offered(&IoError::from(kind)), "{kind:?}");
    }
    // EPERM, as macOS answers for a protected folder.
    assert!(super::sync_not_offered(&IoError::from_raw_os_error(1)));
    for kind in [
        ErrorKind::Other,
        ErrorKind::StorageFull,
        ErrorKind::NotFound,
    ] {
        assert!(!super::sync_not_offered(&IoError::from(kind)), "{kind:?}");
    }
}

#[test]
fn a_competing_creator_wins_after_the_temporary_file_is_written() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("output.bin");
    let result = atomic_create_with(&path, |file| {
        file.write_all(b"losing content")?;
        std::fs::write(&path, b"competing content")?;
        Ok(())
    });
    assert!(matches!(result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists));
    assert_eq!(std::fs::read(&path)?, b"competing content");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[test]
fn two_concurrent_creators_publish_exactly_one_complete_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("output.bin");
    let ready = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let create = |bytes: &'static [u8]| {
            let path = &path;
            let ready = &ready;
            scope.spawn(move || {
                atomic_create_with(path, |file| {
                    file.write_all(bytes)?;
                    ready.wait();
                    Ok(())
                })
            })
        };
        let a = create(b"first complete file");
        let b = create(b"second complete file");
        (a.join(), b.join())
    });
    let (a, b) = (
        results
            .0
            .map_err(|_| Error::Invalid("creator panicked".into()))?,
        results
            .1
            .map_err(|_| Error::Invalid("creator panicked".into()))?,
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let loser = if a.is_err() { a } else { b };
    assert!(matches!(loser, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists));
    let bytes = std::fs::read(&path)?;
    assert!(bytes == b"first complete file" || bytes == b"second complete file");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[test]
fn staged_path_writers_publish_the_replaced_file_and_clean_up() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("output.solidcraft");
    let staged = StagedNew::new(&path)?;
    assert_eq!(staged.path().extension(), path.extension());
    assert!(!path.exists());
    assert!(!staged.path().exists(), "Save As must see a new path");
    std::fs::write(staged.path(), b"initial external output")?;
    atomic_write(staged.path(), b"external writer replaced the stage")?;
    staged.persist()?;
    assert_eq!(std::fs::read(&path)?, b"external writer replaced the stage");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    assert!(
        matches!(StagedNew::new(&path), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
    );
    let abandoned = dir.path().join("abandoned.solidcraft");
    let stage = StagedNew::new(&abandoned)?;
    std::fs::write(stage.path(), b"partial")?;
    drop(stage);
    assert!(!abandoned.exists());
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[test]
fn staged_path_writers_refuse_a_target_created_before_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("output.solidcraft");
    let staged = StagedNew::new(&path)?;
    atomic_write(staged.path(), b"native content")?;
    std::fs::write(&path, b"competing content")?;
    assert!(
        matches!(staged.persist(), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
    );
    assert_eq!(std::fs::read(&path)?, b"competing content");
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

#[test]
fn creating_a_project_never_replaces_an_existing_container() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.sparksmith");
    let file = Engine::demo()?.to_file();
    create_project(&path, &file)?;
    assert_eq!(read_project(&path)?, file);
    let bytes = std::fs::read(&path)?;
    assert!(
        matches!(create_project(&path, &Engine::profiled()?.to_file()), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists)
    );
    assert_eq!(std::fs::read(&path)?, bytes);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

/// Bytes past which the indented document used to be refused on save
/// (review finding 11): the reproductions below need more than this.
const OLD_SAVE_CAP: usize = 16 * 1024 * 1024;

/// The showcase project with `count` copies of one of its tracks, as a
/// document read from a file would hold them.
fn with_tracks(count: usize) -> Result<format::EditorFile> {
    let mut file = Engine::showcase()?.to_file();
    let project = &mut file.project;
    let track = project
        .tracks
        .first()
        .cloned()
        .ok_or_else(|| Error::Invalid("the showcase has a track".into()))?;
    let mut next = project.next_id;
    for _ in 0..count {
        let mut copy = track.clone();
        copy.id = next;
        next += 1;
        project.tracks.push(copy);
    }
    project.next_id = next;
    file.validate()?;
    Ok(file)
}

/// Read path of finding 11: a large project whose old indented JSON exceeds
/// the old 16 MiB cap saves in the F3 tree container, keeps a recovery
/// snapshot and reopens unchanged.
#[test]
fn a_project_that_opens_from_a_compact_file_saves_and_recovers() -> Result<()> {
    let file = with_tracks(140_000)?;
    let indented = format::tree_document_len(&file, usize::MAX)?;
    assert!(indented > OLD_SAVE_CAP, "indented {indented}");
    let dir = tempfile::tempdir()?;
    let opened = dir.path().join("compact.sparksmith");
    write_project(&opened, &file)?;
    let read = read_project(&opened)?;
    let saved = dir.path().join("saved.sparksmith");
    write_project(&saved, &read)?;
    assert_eq!(read_project(&saved)?, read);
    let mut store = crate::recovery::RecoveryStore::new(&dir.path().join("recovery"))?;
    store.write(&read, Some(&opened))?;
    let snapshot = store
        .path()
        .ok_or_else(|| Error::Invalid("a snapshot path".into()))?;
    assert_eq!(crate::recovery::read(snapshot)?.document, read);
    Ok(())
}

/// Authoring path of finding 11: notes added through the engine grow the
/// saved document past the old cap; the project still saves, recovers
/// and reopens as the engine holds it.
#[test]
fn a_project_authored_past_the_old_cap_saves_and_recovers() -> Result<()> {
    use sparksmith_core::SheetItem;
    use sparksmith_core::schematic::SchematicCommand;
    use sparksmith_core::units::{Nm, PointNm};
    let mut engine = Engine::demo()?;
    // Quotes are escaped when saved: each note writes about 8 KiB.
    let text = format!("{}a", "\"".repeat(4095));
    let note = |n: usize| -> Result<Operation> {
        let mm = |v: i64| Nm::try_new(v * 1_000_000).ok_or_else(|| Error::Invalid("nm".into()));
        Ok(Operation::Schematic(SchematicCommand::AddDrawing {
            sheet: None,
            item: SheetItem::Text {
                at: PointNm {
                    x_nm: mm((n % 200) as i64)?,
                    y_nm: mm((n / 200) as i64)?,
                },
                text: text.clone(),
                height_nm: mm(2)?,
                rotation: Default::default(),
            },
        }))
    };
    for batch in 0..9 {
        let operations = (0..sparksmith_core::MAX_BATCH)
            .map(|n| note(batch * sparksmith_core::MAX_BATCH + n))
            .collect::<Result<Vec<_>>>()?;
        engine.apply_all_hosted(engine.revision(), operations, Default::default())?;
    }
    let file = engine.to_file();
    let indented = format::tree_document_len(&file, usize::MAX)?;
    assert!(indented > OLD_SAVE_CAP, "indented {indented}");
    let dir = tempfile::tempdir()?;
    let saved = dir.path().join("authored.sparksmith");
    write_project(&saved, &file)?;
    assert_eq!(Engine::from_file(read_project(&saved)?)?.to_file(), file);
    let mut store = crate::recovery::RecoveryStore::new(&dir.path().join("recovery"))?;
    store.write(&file, None)?;
    let snapshot = store
        .path()
        .ok_or_else(|| Error::Invalid("a snapshot path".into()))?;
    assert_eq!(
        Engine::from_file(crate::recovery::read(snapshot)?.document)?.to_file(),
        file
    );
    Ok(())
}

/// A document the writer could not write again is refused when read,
/// naming why, so no project opens that cannot be saved.
#[test]
fn a_project_too_large_to_save_again_is_refused_at_open() -> Result<()> {
    let file = with_tracks(10)?;
    // Measured as its first save writes it: with the identity it is given.
    let mut identified = file.clone();
    identified.project.production.project_id =
        Some("00000000-0000-4000-8000-000000000000".to_owned());
    let len = format::tree_document_len(&identified, usize::MAX)?;
    assert!(container::admit(&file, len).is_ok());
    let refused = container::admit(&file, len - 1)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(
        refused.contains("not opened because it could not be saved again"),
        "{refused}"
    );
    Ok(())
}

/// Review finding 15: a document that fits the limit only without the
/// identity its first save gives it is refused at open, as the writer
/// refuses it, so no project opens whose first save fails; with room for
/// the identity it opens.
#[test]
fn a_project_whose_first_save_would_not_fit_is_refused_at_open() -> Result<()> {
    let file = with_tracks(10)?;
    assert!(file.project.production.project_id.is_none());
    let bare = format::tree_document_len(&file, usize::MAX)?;
    let mut identified = file.clone();
    identified.project.production.project_id =
        Some("00000000-0000-4000-8000-000000000000".to_owned());
    let with_identity = format::tree_document_len(&identified, usize::MAX)?;
    assert!(with_identity > bare);
    let refused = container::admit(&file, bare)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(
        refused.contains("not opened because it could not be saved again"),
        "{refused}"
    );
    assert!(container::admit(&file, with_identity).is_ok());
    Ok(())
}

/// Finding 9: two editors open one project. The first save replaces it;
/// the second, still holding what it opened, finds the file changed and
/// keeps both versions: the first editor's file as it saved it, and the
/// second's document in a new file beside it.
#[test]
fn a_second_save_of_one_opened_file_keeps_both_versions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("shared.sparksmith");
    write_project(&path, &Engine::demo()?.to_file())?;
    let (_, opened_a) = open_project(&path)?;
    let (_, opened_b) = open_project(&path)?;
    assert_eq!(opened_a, opened_b);

    let mut a = Engine::demo()?;
    unfinished(&mut a)?;
    let a = a.to_file();
    let b = Engine::profiled()?.to_file();
    let saved_a = save_project(&path, &a, Some(opened_a))?;
    assert_eq!(open_project(&path)?, (a.clone(), saved_a));

    let Err(Error::Conflict(conflict)) = save_project(&path, &b, Some(opened_b)) else {
        return Err(Error::Invalid(
            "the second save must find a conflict".into(),
        ));
    };
    assert_eq!(conflict.path, path);
    assert_eq!(
        conflict.kept,
        dir.path().join("shared (conflict 1).sparksmith")
    );
    assert_eq!(open_project(&path)?, (a, saved_a), "the first save is kept");
    assert_eq!(
        open_project(&conflict.kept)?,
        (b.clone(), conflict.identity)
    );
    let message = Error::Conflict(conflict.clone()).to_string();
    assert!(
        message.contains("changed on disk since it was opened"),
        "{message}"
    );
    assert!(
        message.contains("shared (conflict 1).sparksmith"),
        "{message}"
    );
    // The kept file is the second editor's file now: its next save there
    // goes through.
    save_project(&conflict.kept, &b, Some(conflict.identity))?;
    // No temporary file is left behind.
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 2);
    Ok(())
}

/// A program that rewrites the file in place (not through these
/// writers) is noticed too: the identity is of the bytes, not the inode.
#[test]
fn a_file_rewritten_in_place_is_not_replaced() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.sparksmith");
    write_project(&path, &Engine::demo()?.to_file())?;
    let (_, opened) = open_project(&path)?;
    let other = dir.path().join("other.sparksmith");
    write_project(&other, &Engine::profiled()?.to_file())?;
    std::fs::write(&path, std::fs::read(&other)?)?;
    let before = std::fs::read(&path)?;
    assert!(matches!(
        save_project(&path, &Engine::demo()?.to_file(), Some(opened)),
        Err(Error::Conflict(_))
    ));
    assert_eq!(std::fs::read(&path)?, before);
    Ok(())
}

/// Two writers saving one opened file at once: the check and the
/// replacement are one step, so exactly one replaces it and the other
/// keeps its version beside it.
#[test]
fn concurrent_saves_of_one_opened_file_replace_it_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("race.sparksmith");
    write_project(&path, &Engine::demo()?.to_file())?;
    let (_, opened) = open_project(&path)?;
    let a = Engine::profiled()?.to_file();
    let mut b = Engine::demo()?;
    unfinished(&mut b)?;
    let b = b.to_file();
    for _ in 0..8 {
        write_project(&path, &Engine::demo()?.to_file())?;
        for entry in std::fs::read_dir(dir.path())? {
            let entry = entry?.path();
            if entry != path {
                std::fs::remove_file(entry)?;
            }
        }
        let ready = std::sync::Barrier::new(2);
        let (ra, rb) = std::thread::scope(|scope| {
            let save = |file: format::EditorFile| {
                let (path, ready) = (&path, &ready);
                scope.spawn(move || {
                    ready.wait();
                    save_project(path, &file, Some(opened))
                })
            };
            let (first, second) = (save(a.clone()), save(b.clone()));
            (first.join(), second.join())
        });
        // One that met the other's lock is refused at once and tries again.
        let tried = |result: Result<DiskIdentity>, file: &format::EditorFile| match result {
            Err(Error::InUse(_)) => save_project(&path, file, Some(opened)),
            done => done,
        };
        let (ra, rb) = (
            tried(
                ra.map_err(|_| Error::Invalid("a saver panicked".into()))?,
                &a,
            ),
            tried(
                rb.map_err(|_| Error::Invalid("a saver panicked".into()))?,
                &b,
            ),
        );
        let replaced = usize::from(ra.is_ok()) + usize::from(rb.is_ok());
        assert_eq!(replaced, 1, "{ra:?} {rb:?}");
        let (winner, loser, kept) = match (&ra, &rb) {
            (Ok(_), Err(Error::Conflict(c))) => (&a, &b, c),
            (Err(Error::Conflict(c)), Ok(_)) => (&b, &a, c),
            other => return Err(Error::Invalid(format!("{other:?}"))),
        };
        assert_eq!(&read_project(&path)?, winner);
        assert_eq!(&read_project(&kept.kept)?, loser);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn saving_through_absolute_and_relative_links_keeps_the_link_and_both_writers() -> Result<()> {
    for relative in [true, false] {
        let dir = tempfile::tempdir()?;
        let boards = dir.path().join("boards");
        std::fs::create_dir(&boards)?;
        let target = boards.join("board.sparksmith");
        let alias = dir.path().join("alias.sparksmith");
        let link = if relative {
            PathBuf::from("boards/board.sparksmith")
        } else {
            target.clone()
        };
        let mut file = Engine::demo()?.to_file();
        write_project(&target, &file)?;
        std::os::unix::fs::symlink(&link, &alias)?;
        let (_, original) = open_project(&alias)?;
        file.project.name = "First edit".into();
        let saved = save_project(&alias, &file, Some(original))?;
        assert_eq!(std::fs::read_link(&alias)?, link);
        assert_eq!(open_project(&target)?, (file.clone(), saved));
        file.project.name = "Concurrent edit".into();
        write_project(&target, &file)?;
        let mut mine = file.clone();
        mine.project.name = "Local edit".into();
        let Err(Error::Conflict(conflict)) = save_project(&alias, &mine, Some(saved)) else {
            return Err(Error::Invalid("expected a competing edit".into()));
        };
        assert_eq!(std::fs::read_link(&alias)?, link);
        assert_eq!(read_project(&alias)?, file);
        assert_eq!(read_project(&conflict.kept)?, mine);
        assert_eq!(
            conflict.kept.parent(),
            Some(boards.canonicalize()?.as_path())
        );
    }
    Ok(())
}

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Result<Vec<String>> {
    let mut names = std::fs::read_dir(dir)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

/// A set of new files is published whole or not at all: whichever file is
/// taken meanwhile, the ones already placed are removed again, the taken
/// one is untouched and no staging folder stays. A set dropped before it
/// is published leaves nothing either.
#[test]
fn a_set_of_new_files_is_published_whole_or_not_at_all() -> Result<()> {
    let files = ["a.json", "a.md", "a.sparksmith"];
    let staged = |dir: &Path| -> Result<NewSet> {
        let mut set = NewSet::beside(&dir.join("a.sparksmith"))?;
        for file in files {
            std::fs::write(set.stage(&dir.join(file))?, b"ours")?;
        }
        Ok(set)
    };
    for taken in files {
        let dir = tempfile::tempdir()?;
        let set = staged(dir.path())?;
        std::fs::write(dir.path().join(taken), b"theirs")?;
        let refused = set.publish().err().map(|e| e.to_string());
        assert!(
            refused.as_ref().is_some_and(|e| e.contains(taken)),
            "{refused:?}"
        );
        assert_eq!(names(dir.path())?, [taken]);
        assert_eq!(std::fs::read(dir.path().join(taken))?, b"theirs");
    }
    let dir = tempfile::tempdir()?;
    drop(staged(dir.path())?);
    assert!(names(dir.path())?.is_empty());
    staged(dir.path())?.publish()?;
    assert_eq!(names(dir.path())?, files);
    Ok(())
}

/// A file written into a write-protected folder is refused in words, of the
/// folder, never the hidden temporary file it could not make (run 3, A27).
#[cfg(unix)]
#[test]
fn a_write_protected_folder_is_said_in_words() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let folder = dir.path().join("kept");
    std::fs::create_dir(&folder)?;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555))?;
    let refused = atomic_write(&folder.join("schematic.pdf"), b"%PDF");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755))?;
    let said = refused.err().map(|e| e.to_string()).unwrap_or_default();
    assert_eq!(
        said,
        format!(
            "Choose another folder: {} is write-protected, so nothing can be written in it",
            folder.display()
        )
    );
    assert_eq!(std::fs::read_dir(&folder)?.count(), 0);
    Ok(())
}

/// A resolved Windows path is named without its `\\?\` prefix; others stay.
#[test]
fn a_path_is_named_as_a_person_reads_it() {
    use std::path::{Path, PathBuf};
    assert_eq!(
        super::shown(Path::new(r"\\?\C:\Users\me\board.solidcraft")),
        PathBuf::from(r"C:\Users\me\board.solidcraft")
    );
    assert_eq!(
        super::shown(Path::new(r"\\?\UNC\server\share\board.sparksmith")),
        PathBuf::from(r"\\server\share\board.sparksmith")
    );
    assert_eq!(
        super::shown(Path::new("/home/me/board.sparksmith")),
        PathBuf::from("/home/me/board.sparksmith")
    );
}

// ---------------------------------------------------------------------------
// F4 Folder Store tests
// ---------------------------------------------------------------------------

#[test]
fn folder_project_round_trips_and_matches_zip_tree_digest() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder_path = dir.path().join("board-folder.sparksmith");
    let zip_path = dir.path().join("board-zip.sparksmith");

    let mut file = Engine::showcase()?.to_file();
    for fill in file.project.fills.iter_mut() {
        fill.computed = None;
    }

    let folder_id = write_project_folder(&folder_path, &file)?;
    assert!(folder_path.is_dir());
    assert!(folder_path.join(".gitattributes").is_file());
    assert!(folder_path.join(format::MANIFEST_PATH).is_file());
    assert!(folder_path.join("boards/main/tracks.jsonl").is_file());

    // open_project and read_project auto-detect folder vs ZIP.
    let (reopened_folder, opened_id) = open_project(&folder_path)?;
    assert_eq!(opened_id, folder_id);
    assert_eq!(reopened_folder, file);

    // Save the same project as ZIP and verify Folder <-> ZIP produce the
    // exact same FileSet::digest().
    write_project(&zip_path, &file)?;
    assert!(zip_path.is_file());
    let reopened_zip = read_project(&zip_path)?;
    assert_eq!(reopened_zip, reopened_folder);
    let zip_tree_digest = format::encode_tree(&reopened_zip)?.digest();
    assert_eq!(folder_id.0.to_string(), zip_tree_digest);

    // Re-saving unchanged ZIP produces identical bytes and SHA-256.
    let zip_bytes_1 = std::fs::read(&zip_path)?;
    write_project(&zip_path, &reopened_zip)?;
    assert_eq!(std::fs::read(&zip_path)?, zip_bytes_1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn folder_save_writes_only_changed_files_and_skips_unchanged_saves() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir()?;
    let folder_path = dir.path().join("delta.sparksmith");
    let mut file = Engine::showcase()?.to_file();
    for fill in file.project.fills.iter_mut() {
        fill.computed = None;
    }

    let id1 = write_project_folder(&folder_path, &file)?;
    let manifest_ino = std::fs::metadata(folder_path.join(format::MANIFEST_PATH))?.ino();
    let tracks_ino = std::fs::metadata(folder_path.join("boards/main/tracks.jsonl"))?.ino();
    let nets_ino = std::fs::metadata(folder_path.join("boards/main/circuit/nets.jsonl"))?.ino();

    // Unchanged save through save_project auto-detects folder and writes zero files.
    let id2 = save_project(&folder_path, &file, Some(id1))?;
    assert_eq!(id2, id1);
    assert_eq!(
        std::fs::metadata(folder_path.join(format::MANIFEST_PATH))?.ino(),
        manifest_ino
    );
    assert_eq!(
        std::fs::metadata(folder_path.join("boards/main/tracks.jsonl"))?.ino(),
        tracks_ino
    );

    // Edit ONE track: ONLY boards/main/tracks.jsonl gets replaced.
    if let Some(track) = file.project.tracks.first_mut() {
        track.locked = !track.locked;
    }
    let id3 = save_project(&folder_path, &file, Some(id2))?;
    assert_ne!(id3, id2);
    assert_ne!(
        std::fs::metadata(folder_path.join("boards/main/tracks.jsonl"))?.ino(),
        tracks_ino,
        "changed boards/main/tracks.jsonl must be replaced atomically"
    );
    assert_eq!(
        std::fs::metadata(folder_path.join(format::MANIFEST_PATH))?.ino(),
        manifest_ino,
        "unchanged manifest must not be rewritten"
    );
    assert_eq!(
        std::fs::metadata(folder_path.join("boards/main/circuit/nets.jsonl"))?.ino(),
        nets_ino,
        "unchanged nets must not be rewritten"
    );
    assert_eq!(read_project(&folder_path)?, file);
    Ok(())
}

#[test]
fn folder_ignores_git_and_ds_store_but_refuses_unknown_files_and_legacy_project_json() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let folder_path = dir.path().join("strict.sparksmith");
    let file = Engine::demo()?.to_file();
    write_project_folder(&folder_path, &file)?;

    // Allowed ignored entries: .git/, .gitignore, .DS_Store (root and nested).
    std::fs::create_dir(folder_path.join(".git"))?;
    std::fs::write(folder_path.join(".git/HEAD"), b"ref: refs/heads/main\n")?;
    std::fs::write(folder_path.join(".gitignore"), b"*.bak\n")?;
    std::fs::write(folder_path.join(".DS_Store"), b"mac")?;
    std::fs::write(folder_path.join("boards/main/.DS_Store"), b"mac")?;
    assert_eq!(read_project(&folder_path)?, file);

    // Unknown file is refused by name.
    let rogue = folder_path.join("notes.txt");
    std::fs::write(&rogue, b"rogue")?;
    let err = read_project(&folder_path)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("notes.txt"), "{err}");
    std::fs::remove_file(&rogue)?;

    // Legacy project.json inside folder is refused cleanly.
    let legacy = folder_path.join(format::CONTAINER_DOCUMENT);
    std::fs::write(&legacy, b"{}")?;
    let err = read_project(&folder_path)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("legacy project.json"), "{err}");
    std::fs::remove_file(&legacy)?;

    // Empty unknown directory is refused by name.
    let empty_dir = folder_path.join("scratch");
    std::fs::create_dir(&empty_dir)?;
    let err = read_project(&folder_path)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("scratch"), "{err}");
    std::fs::remove_dir(&empty_dir)?;

    // Unified optional sections & disposable cache/thumbnail.{json,png} do not pollute FileSet::digest.
    let (_, id_before) = open_project(&folder_path)?;
    let thumb = ProjectThumbnail {
        metadata_json: br#"{"width":128,"height":128}"#.to_vec(),
        png_bytes: vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
    };
    let id_after_thumb = write_project_thumbnail(&folder_path, &thumb)?;
    assert_eq!(id_after_thumb, id_before);
    assert_eq!(read_project_thumbnail(&folder_path)?, Some(thumb.clone()));
    std::fs::create_dir_all(folder_path.join("mechanical"))?;
    std::fs::write(folder_path.join("mechanical/shell.sc"), b"// shell\n")?;
    std::fs::create_dir_all(folder_path.join("assemblies"))?;
    std::fs::write(
        folder_path.join("assemblies/main.json"),
        b"{\"version\":1}\n",
    )?;
    let (reopened, id_with_extras) = open_project(&folder_path)?;
    assert_eq!(reopened, file);
    // Saving with expected identity succeeds and preserves cache/mechanical/assemblies.
    let mut edited = file.clone();
    edited.project.name = "Edited Folder".into();
    let _ = save_project(&folder_path, &edited, Some(id_with_extras))?;
    assert_eq!(read_project_thumbnail(&folder_path)?, Some(thumb));
    assert!(folder_path.join("mechanical/shell.sc").is_file());
    assert!(folder_path.join("assemblies/main.json").is_file());
    // Forward-compat folder open also works cleanly.
    let (compat, _) = open_project_compat(&folder_path)?;
    assert_eq!(compat.file, edited);
    assert!(compat.warnings.is_empty());

    assert_eq!(read_project(&folder_path)?, edited);
    Ok(())
}

#[test]
fn folder_detects_external_changes_and_keeps_conflict_copy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder_path = dir.path().join("shared-folder.sparksmith");
    let original = Engine::demo()?.to_file();
    let id1 = write_project_folder(&folder_path, &original)?;

    // Writer A saves an edit.
    let mut edit_a = original.clone();
    edit_a.project.name = "Writer A".into();
    save_project(&folder_path, &edit_a, Some(id1))?;

    // Writer B tries to save against stale id1 -> Conflict with kept folder.
    let mut edit_b = original.clone();
    edit_b.project.name = "Writer B".into();
    let Err(Error::Conflict(conflict)) = save_project(&folder_path, &edit_b, Some(id1)) else {
        return Err(Error::Invalid("expected folder conflict".into()));
    };
    assert!(conflict.kept.is_dir());
    assert_eq!(read_project(&folder_path)?, edit_a);
    assert_eq!(read_project(&conflict.kept)?, edit_b);
    Ok(())
}

#[test]
fn folder_replays_interrupted_save_journal_on_open() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder_path = dir.path().join("journaled.sparksmith");
    let original = Engine::demo()?.to_file();
    write_project_folder(&folder_path, &original)?;

    let mut updated = original.clone();
    updated.project.name = "Recovered From Journal".into();
    let updated_tree = format::encode_tree(&updated)?;
    let new_manifest = updated_tree
        .get(format::MANIFEST_PATH)
        .ok_or_else(|| Error::Invalid("manifest".into()))?
        .as_slice();
    let sha = sparksmith_core::library::bundle::asset_hash(new_manifest).to_string();

    // Simulate a crash right after writing `.sparksmith-journal.json` before
    // renaming the staged manifest into place.
    let stage = folder_path.join(".sparksmith-stage");
    std::fs::create_dir(&stage)?;
    std::fs::write(stage.join("f000000"), new_manifest)?;
    let journal = serde_json::json!({
        "version": 1,
        "writes": [{
            "path": format::MANIFEST_PATH,
            "staged": "f000000",
            "sha256": sha,
        }],
        "deletes": [],
    });
    std::fs::write(
        folder_path.join(folder::JOURNAL_FILE),
        serde_json::to_vec(&journal)?,
    )?;

    // Opening finishes the journal and reads the updated project.
    let reopened = read_project(&folder_path)?;
    assert_eq!(reopened, updated);
    assert!(!folder_path.join(folder::JOURNAL_FILE).exists());
    assert!(!stage.exists());
    Ok(())
}

#[test]
fn folder_reports_git_lfs_pointer_with_pull_guidance() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder_path = dir.path().join("lfs.sparksmith");
    let asset = container::tests::packed(b"binary solid model".to_vec(), "model/step");
    let file = container::tests::with_assets(vec![asset.clone()])?;
    write_project_folder(&folder_path, &file)?;

    // Replace the asset file with a Git LFS pointer.
    let asset_path = folder_path.join(container::asset_name(asset.hash));
    std::fs::write(
        &asset_path,
        b"version https://git-lfs.github.com/spec/v1\noid sha256:0000\nsize 18\n",
    )?;
    let err = read_project(&folder_path)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("git lfs pull"), "{err}");
    Ok(())
}

#[test]
fn zip_resave_preserves_assemblies_mechanical_and_cache_entries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("unified.sparksmith");
    let file = Engine::demo()?.to_file();
    let tree = format::encode_tree(&file)?;

    // Build an initial ZIP containing board files plus assemblies/, mechanical/, and cache/.
    let assembly_bytes = br#"{"format":"sparksmith/assembly","version":1}"#.to_vec();
    let shell_bytes = vec![0x00, 0xFF, b'S', b'C', 0x89, 0xAB, 0xCD, 0xEF];
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x01];
    let mut entries: Vec<(String, Vec<u8>, zip::CompressionMethod)> = tree
        .iter()
        .map(|(p, b)| {
            (
                p.to_owned(),
                b.as_slice().to_vec(),
                zip::CompressionMethod::Deflated,
            )
        })
        .collect();
    entries.push((
        "assemblies/system.json".to_owned(),
        assembly_bytes.clone(),
        zip::CompressionMethod::Deflated,
    ));
    entries.push((
        "mechanical/shell.sc".to_owned(),
        shell_bytes.clone(),
        zip::CompressionMethod::Stored,
    ));
    entries.push((
        "cache/thumbnail.png".to_owned(),
        png_bytes.clone(),
        zip::CompressionMethod::Stored,
    ));
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let raw_entries: Vec<(&str, &[u8], zip::CompressionMethod)> = entries
        .iter()
        .map(|(p, b, m)| (p.as_str(), b.as_slice(), *m))
        .collect();
    container::tests::raw_zip(&path, &raw_entries)?;

    let (opened, id) = open_project(&path)?;
    assert_eq!(opened, file);

    // Modify the board and re-save into the same ZIP.
    let mut edited = file.clone();
    edited.project.name = "Updated Unified Project".into();
    let _id2 = save_project(&path, &edited, Some(id))?;
    assert_eq!(read_project(&path)?, edited);

    // Verify all three non-board entries survived unchanged.
    let mut archive = zip::ZipArchive::new(std::fs::File::open(&path)?)
        .map_err(|e| Error::Invalid(e.to_string()))?;
    for (name, expected) in [
        ("assemblies/system.json", assembly_bytes.as_slice()),
        ("mechanical/shell.sc", shell_bytes.as_slice()),
        ("cache/thumbnail.png", png_bytes.as_slice()),
    ] {
        let mut entry = archive
            .by_name(name)
            .map_err(|e| Error::Invalid(format!("missing {name}: {e}")))?;
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut got)?;
        assert_eq!(got.as_slice(), expected, "preserved bytes for {name}");
    }
    Ok(())
}

#[test]
fn folder_second_save_with_assemblies_and_mechanical_has_no_false_conflict() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder_path = dir.path().join("unified-folder.sparksmith");
    let file = Engine::demo()?.to_file();
    write_project_folder(&folder_path, &file)?;

    std::fs::create_dir_all(folder_path.join("assemblies"))?;
    std::fs::write(
        folder_path.join("assemblies/system.json"),
        b"{\"format\":\"sparksmith/assembly\",\"version\":1}\n",
    )?;
    std::fs::create_dir_all(folder_path.join("mechanical"))?;
    std::fs::write(
        folder_path.join("mechanical/shell.sc"),
        [0x00, 0xFF, b'S', b'C', 0x01, 0x02],
    )?;

    let (_opened, id0) = open_project(&folder_path)?;

    // First save returns a DiskIdentity that must include assemblies/ and mechanical/.
    let mut first_edit = file.clone();
    first_edit.project.name = "First Save".into();
    let id1 = save_project(&folder_path, &first_edit, Some(id0))?;

    // Second save using id1 must succeed with NO false Error::Conflict.
    let mut second_edit = first_edit.clone();
    second_edit.project.name = "Second Save".into();
    let id2 = save_project(&folder_path, &second_edit, Some(id1))?;
    assert_eq!(open_project(&folder_path)?.1, id2);
    assert_eq!(read_project(&folder_path)?, second_edit);
    assert!(folder_path.join("assemblies/system.json").is_file());
    assert!(folder_path.join("mechanical/shell.sc").is_file());
    Ok(())
}

#[test]
fn mechanical_binary_cad_files_accepted_in_folder_and_zip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = Engine::demo()?.to_file();
    let binary_payload: Vec<u8> = vec![0xFF, 0xFE, 0x00, 0x80, 0x81, 0xAA, 0xBB, 0xCC];
    let cad_files = [
        "mechanical/body.solidcraft",
        "mechanical/shell.sc",
        "mechanical/bracket.step",
        "mechanical/preview.glb",
    ];

    // Folder form: non-UTF-8 binary CAD files open and survive re-save cleanly.
    let folder_path = dir.path().join("mech-folder.sparksmith");
    write_project_folder(&folder_path, &file)?;
    std::fs::create_dir_all(folder_path.join("mechanical"))?;
    for rel in &cad_files {
        std::fs::write(folder_path.join(rel), &binary_payload)?;
    }
    let (opened_folder, fid) = open_project(&folder_path)?;
    assert_eq!(opened_folder, file);
    let mut edited = file.clone();
    edited.project.name = "Mech Folder".into();
    save_project(&folder_path, &edited, Some(fid))?;
    for rel in &cad_files {
        assert_eq!(std::fs::read(folder_path.join(rel))?, binary_payload);
    }

    // ZIP form: non-UTF-8 binary CAD files open and survive re-save cleanly.
    let zip_path = dir.path().join("mech-zip.sparksmith");
    let tree = format::encode_tree(&file)?;
    let mut entries: Vec<(String, Vec<u8>, zip::CompressionMethod)> = tree
        .iter()
        .map(|(p, b)| {
            (
                p.to_owned(),
                b.as_slice().to_vec(),
                zip::CompressionMethod::Deflated,
            )
        })
        .collect();
    for rel in &cad_files {
        entries.push((
            (*rel).to_owned(),
            binary_payload.clone(),
            zip::CompressionMethod::Stored,
        ));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let raw_entries: Vec<(&str, &[u8], zip::CompressionMethod)> = entries
        .iter()
        .map(|(p, b, m)| (p.as_str(), b.as_slice(), *m))
        .collect();
    container::tests::raw_zip(&zip_path, &raw_entries)?;
    let (opened_zip, zid) = open_project(&zip_path)?;
    assert_eq!(opened_zip, file);
    save_project(&zip_path, &edited, Some(zid))?;
    let mut archive = zip::ZipArchive::new(std::fs::File::open(&zip_path)?)
        .map_err(|e| Error::Invalid(e.to_string()))?;
    for rel in &cad_files {
        let mut entry = archive
            .by_name(rel)
            .map_err(|e| Error::Invalid(format!("missing {rel}: {e}")))?;
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut got)?;
        assert_eq!(got, binary_payload, "zip binary CAD file {rel}");
    }
    Ok(())
}

/// R2 IO-P1-3: overwriting an existing multi-board/unified project with an
/// unrelated single-board project (via Save As / `expected = None`, or with a
/// mismatched `project_id`) must NOT silently graft foreign sibling boards,
/// assemblies, mechanical files, or cache thumbnails into the saved file;
/// normal in-place single-board edits of the SAME project must still preserve
/// them.
#[test]
fn single_board_save_over_unrelated_project_does_not_graft_foreign_entries() -> Result<()> {
    let dir = tempfile::tempdir()?;

    let alpha_id = "11111111-1111-4111-8111-111111111111";
    let beta_id = "22222222-2222-4222-8222-222222222222";

    // Build Project A (multi-board + assemblies + mechanical + cache, project_id = alpha_id).
    let mut proj_a_main = Engine::demo()?.to_file();
    proj_a_main.project.name = "Alpha".into();
    proj_a_main.project.production.project_id = Some(alpha_id.into());

    let mut proj_a_sensor = Engine::demo()?.to_file();
    proj_a_sensor.project.name = "Alpha".into();
    proj_a_sensor.project.production.project_id = Some(alpha_id.into());

    let mut boards_a = std::collections::BTreeMap::new();
    boards_a.insert("main".to_owned(), proj_a_main.clone());
    boards_a.insert("sensor".to_owned(), proj_a_sensor);

    let mut extra_a = std::collections::BTreeMap::new();
    extra_a.insert(
        "assemblies/system.json".to_owned(),
        sparksmith_core::model::PreservedEntry::Text(std::sync::Arc::from(
            br#"{"format":"sparksmith/assembly","version":1}"#.as_slice(),
        )),
    );
    extra_a.insert(
        "mechanical/shell.sc".to_owned(),
        sparksmith_core::model::PreservedEntry::Binary(std::sync::Arc::from(
            [0x00u8, 0xFF, b'S', b'C'].as_slice(),
        )),
    );

    let multi_a = sparksmith_core::format::MultiBoardFile {
        version: format::FILE_VERSION,
        kind: sparksmith_core::model::ProjectKind::Project,
        name: "Alpha".into(),
        project_id: Some(alpha_id.into()),
        min_reader_version: format::FILE_VERSION,
        required_features: Vec::new(),
        material_table: proj_a_main.project.material_table,
        next_definition_id: proj_a_main.project.next_definition_id,
        library: proj_a_main.project.library.clone(),
        drafts: proj_a_main.drafts.clone(),
        board_entries: vec![
            sparksmith_core::model::BoardManifestEntry {
                id: "main".into(),
                name: "Main".into(),
                path: "boards/main".into(),
            },
            sparksmith_core::model::BoardManifestEntry {
                id: "sensor".into(),
                name: "Sensor".into(),
                path: "boards/sensor".into(),
            },
        ],
        boards: boards_a,
        assemblies: vec![sparksmith_core::model::AssemblyManifestEntry {
            id: "system".into(),
            name: "System".into(),
            path: "assemblies/system.json".into(),
        }],
        mechanical: vec![sparksmith_core::model::MechanicalManifestEntry {
            id: "shell".into(),
            path: "mechanical/shell.sc".into(),
        }],
        extensions: std::collections::BTreeMap::new(),
        extra_entries: extra_a,
    };

    // Distinct single-board Project B (different project_id).
    let mut proj_b = Engine::demo()?.to_file();
    proj_b.project.name = "Beta".into();
    proj_b.project.production.project_id = Some(beta_id.into());

    // Brand-new unsaved single-board Project C (no project_id).
    let mut proj_c = Engine::demo()?.to_file();
    proj_c.project.name = "Gamma".into();
    proj_c.project.production.project_id = None;

    let thumb = ProjectThumbnail {
        metadata_json: br#"{"width":64,"height":64}"#.to_vec(),
        png_bytes: vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
    };

    // 1. ZIP Save As (`expected = None`) of Project B over Project A must drop foreign entries.
    let zip_path = dir.path().join("target.sparksmith");
    write_multi_board_project(&zip_path, &multi_a)?;
    write_project_thumbnail(&zip_path, &thumb)?;
    save_project(&zip_path, &proj_b, None)?;

    let zip_names = |p: &Path| -> Result<Vec<String>> {
        let mut archive = zip::ZipArchive::new(std::fs::File::open(p)?)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let mut names = Vec::new();
        for i in 0..archive.len() {
            let entry = archive
                .by_index(i)
                .map_err(|e| Error::Invalid(e.to_string()))?;
            let name = entry
                .name()
                .map_err(|e| Error::Invalid(e.to_string()))?
                .into_owned();
            names.push(name);
        }
        Ok(names)
    };
    let after_save_as = zip_names(&zip_path)?;
    assert!(
        !after_save_as.iter().any(|n| n.starts_with("boards/sensor/")
            || n.starts_with("assemblies/")
            || n.starts_with("mechanical/")
            || n.starts_with("cache/")),
        "Save As over unrelated ZIP must not preserve foreign entries: {after_save_as:?}"
    );
    assert_eq!(read_project(&zip_path)?, proj_b);

    // 2. ZIP save with mismatched `project_id` even when `expected = Some(id_a)` must not graft.
    write_multi_board_project(&zip_path, &multi_a)?;
    write_project_thumbnail(&zip_path, &thumb)?;
    let (_, id_a) = open_project(&zip_path)?;
    save_project(&zip_path, &proj_b, Some(id_a))?;
    let after_mismatch = zip_names(&zip_path)?;
    assert!(
        !after_mismatch
            .iter()
            .any(|n| n.starts_with("boards/sensor/")
                || n.starts_with("assemblies/")
                || n.starts_with("mechanical/")
                || n.starts_with("cache/")),
        "mismatched project_id save must not preserve foreign ZIP entries: {after_mismatch:?}"
    );

    // 3. ZIP save of unsaved Project C (`project_id = None`) over identified Project A must not graft.
    write_multi_board_project(&zip_path, &multi_a)?;
    let (_, id_a2) = open_project(&zip_path)?;
    save_project(&zip_path, &proj_c, Some(id_a2))?;
    let after_none_id = zip_names(&zip_path)?;
    assert!(
        !after_none_id.iter().any(|n| n.starts_with("boards/sensor/")
            || n.starts_with("assemblies/")
            || n.starts_with("mechanical/")),
        "project_id=None save over identified ZIP must not preserve foreign entries: {after_none_id:?}"
    );

    // 4. Positive case: normal in-place single-board edit of Project A STILL preserves siblings.
    write_multi_board_project(&zip_path, &multi_a)?;
    write_project_thumbnail(&zip_path, &thumb)?;
    let (mut opened_a, id_same) = open_project(&zip_path)?;
    opened_a.project.name = "Alpha Edited".into();
    save_project(&zip_path, &opened_a, Some(id_same))?;
    let after_same = zip_names(&zip_path)?;
    assert!(
        after_same.iter().any(|n| n.starts_with("boards/sensor/")),
        "same-project in-place save must preserve sibling board: {after_same:?}"
    );
    assert!(
        after_same.iter().any(|n| n == "assemblies/system.json"),
        "same-project in-place save must preserve assembly: {after_same:?}"
    );
    assert!(
        after_same.iter().any(|n| n == "mechanical/shell.sc"),
        "same-project in-place save must preserve mechanical: {after_same:?}"
    );
    assert!(
        after_same.iter().any(|n| n == THUMBNAIL_PNG_PATH),
        "same-project in-place save must preserve cache thumbnail: {after_same:?}"
    );

    // 5. Folder Save As (`expected = None`) of Project B over Project A drops foreign entries,
    //    while same-project in-place edit preserves them.
    let folder_path = dir.path().join("target-folder.sparksmith");
    create_multi_board_project_folder(&folder_path, &multi_a)?;
    write_project_thumbnail(&folder_path, &thumb)?;
    save_project(&folder_path, &proj_b, None)?;
    assert!(
        !folder_path.join("boards/sensor").exists(),
        "Folder Save As must remove foreign sibling board"
    );
    assert!(
        !folder_path.join("assemblies/system.json").exists(),
        "Folder Save As must remove foreign assembly"
    );
    assert!(
        !folder_path.join("mechanical/shell.sc").exists(),
        "Folder Save As must remove foreign mechanical"
    );
    assert!(
        !folder_path.join(THUMBNAIL_PNG_PATH).exists(),
        "Folder Save As must remove foreign cache thumbnail"
    );
    assert_eq!(read_project(&folder_path)?, proj_b);

    let folder_same = dir.path().join("same-folder.sparksmith");
    create_multi_board_project_folder(&folder_same, &multi_a)?;
    write_project_thumbnail(&folder_same, &thumb)?;
    let (mut opened_folder_a, fid_same) = open_project(&folder_same)?;
    opened_folder_a.project.name = "Alpha Folder Edited".into();
    save_project(&folder_same, &opened_folder_a, Some(fid_same))?;
    assert!(folder_same.join("boards/sensor/board.json").is_file());
    assert!(folder_same.join("assemblies/system.json").is_file());
    assert!(folder_same.join("mechanical/shell.sc").is_file());
    assert!(folder_same.join(THUMBNAIL_PNG_PATH).is_file());

    Ok(())
}
