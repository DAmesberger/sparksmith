//! The release identity on every manufacturing file: the project's stored
//! identity, not one derived from its editable name, and a revision that
//! names the content of the set, the same in every file of it.
use super::Fallible;
use crate::Engine;
use crate::fabrication::{
    self, FabFile, FabricationOptions, FabricationSet, FileGroup, ProductionSnapshot,
};
use crate::model::production::Waiver;
use crate::model::{PadFinish, Project};
use std::path::Path;

fn set(project: &Project) -> Fallible<FabricationSet> {
    Ok(fabrication::generate(
        &ProductionSnapshot::resolve(project, None)?,
        &FabricationOptions::default(),
        &Default::default(),
    )?)
}

/// `(name, guid, revision)` as each Gerber, drill and job file states it.
fn stated(set: &FabricationSet) -> Fallible<Vec<(String, [String; 3])>> {
    let mut out = Vec::new();
    for file in &set.files {
        let text = String::from_utf8_lossy(&file.bytes);
        let found = if file.name.ends_with(".gbrjob") {
            let json: serde_json::Value = serde_json::from_str(&text)?;
            let id = &json["GeneralSpecs"]["ProjectId"];
            Some(
                [&id["Name"], &id["GUID"], &id["Revision"]]
                    .map(|v| v.as_str().map(str::to_owned).unwrap_or_default()),
            )
        } else {
            text.lines().find_map(|l| {
                let rest = l
                    .strip_prefix("%TF.ProjectId,")
                    .and_then(|r| r.strip_suffix("*%"))
                    .or_else(|| l.strip_prefix("; #@! TF.ProjectId,"))?;
                let mut parts = rest.rsplitn(3, ',');
                let revision = parts.next()?.to_owned();
                let guid = parts.next()?.to_owned();
                let name = parts.next()?.to_owned();
                Some([name, guid, revision])
            })
        };
        if let Some(id) = found {
            out.push((file.name.clone(), id));
        }
    }
    Ok(out)
}

/// The one identity every file of `set` states.
fn identity(set: &FabricationSet) -> Fallible<[String; 3]> {
    let all = stated(set)?;
    let first = all.first().map(|(_, id)| id.clone()).ok_or("no identity")?;
    for (name, id) in &all {
        assert_eq!(id, &first, "{name} states another identity");
    }
    let gerbers = all.iter().filter(|(n, _)| n.ends_with(".gbr")).count();
    let drills = all.iter().filter(|(n, _)| n.ends_with(".drl")).count();
    let jobs = all.iter().filter(|(n, _)| n.ends_with(".gbrjob")).count();
    assert!(gerbers >= 8 && drills >= 1 && jobs == 1, "{all:?}");
    assert_eq!(
        first,
        [
            set.identity.name.clone(),
            set.identity.guid.clone(),
            set.identity.revision.clone()
        ]
    );
    Ok(first)
}

fn with_id(mut project: Project, id: &str) -> Project {
    project.production.board_id = Some(id.into());
    project
}

const A: &str = "0f3c2a10-5b7e-8d21-9a44-61c0de5f7b12";
const B: &str = "7d10e2b4-0c3a-8f55-a1b2-3c4d5e6f7081";

#[test]
fn boards_of_one_name_differ_and_a_rename_keeps_the_identity() -> Fallible<()> {
    let showcase = Engine::showcase()?.project().clone();
    let a = identity(&set(&with_id(showcase.clone(), A))?)?;
    let b = identity(&set(&with_id(showcase.clone(), B))?)?;
    assert_eq!(a[0], b[0], "one name");
    assert_eq!(a[1], A);
    assert_eq!(b[1], B, "two boards of one name are two projects");

    let mut renamed = with_id(showcase, A);
    renamed.name = "Renamed board".into();
    let r = identity(&set(&renamed)?)?;
    assert_eq!(r[0], "Renamed board");
    assert_eq!(r[1], A, "a rename keeps the identity");
    Ok(())
}

#[test]
fn the_revision_names_what_the_files_say() -> Fallible<()> {
    let project = with_id(Engine::showcase()?.project().clone(), A);
    let first = identity(&set(&project)?)?;
    assert_eq!(first[2].len(), 16);
    assert!(first[2].bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(first[2], "1");
    assert_eq!(
        identity(&set(&project)?)?,
        first,
        "the same design, the same release"
    );

    // A different finish changes the job file, so the release.
    let mut finished = project.clone();
    finished.fabrication.pad_finish = PadFinish::Hasl;
    let changed = identity(&set(&finished)?)?;
    assert_eq!(changed[1], first[1]);
    assert_ne!(changed[2], first[2]);

    // The creation date is not content: a dated set is the same release.
    let dated = fabrication::generate(
        &ProductionSnapshot::resolve(&project, None)?,
        &FabricationOptions {
            creation_date: Some("2026-11-22T10:00:00Z".into()),
            ..Default::default()
        },
        &Default::default(),
    )?;
    assert_eq!(identity(&dated)?, first);
    Ok(())
}

/// A save that succeeds: the copy written, then the engine.
fn first_save(engine: &mut Engine, file: &Path, nonce: &str) -> Fallible<()> {
    let given = crate::first_save(&mut engine.document().clone(), file, nonce);
    engine.adopt_first_save(&given);
    Ok(())
}

/// A project first saved takes its identity from its file's name, the
/// host's nonce and what it holds; undo, redo and renames keep it, and a
/// scripted project saved under the same file name reproduces it.
#[test]
fn a_first_save_gives_the_identity_and_undo_keeps_it() -> Fallible<()> {
    let mut engine = Engine::showcase()?;
    assert_eq!(engine.project().production.project_id, None);
    let file = Path::new("boards/one.sparksmith");
    let mut again = Engine::showcase()?;
    first_save(&mut again, file, "")?;
    let mut elsewhere = Engine::showcase()?;
    first_save(&mut elsewhere, Path::new("boards/two.sparksmith"), "")?;

    let revision = engine.revision();
    engine.apply(
        revision,
        crate::Operation::Schematic(crate::schematic::SchematicCommand::RenameProject {
            name: "Before the save".into(),
        }),
    )?;
    first_save(&mut engine, file, "")?;
    let id = engine
        .project()
        .production
        .project_id
        .clone()
        .ok_or("no identity")?;
    assert!(crate::model::production::is_guid(&id), "{id}");
    assert_ne!(Some(&id), again.project().production.project_id.as_ref());
    assert_ne!(
        again.project().production.project_id,
        elsewhere.project().production.project_id,
        "two files, two projects"
    );
    let mut nonced = Engine::showcase()?;
    first_save(&mut nonced, file, "0123abcd")?;
    assert_ne!(
        nonced.project().production.project_id,
        again.project().production.project_id,
        "a host's nonce makes two new projects of one file name two projects"
    );
    let mut replay = Engine::showcase()?;
    first_save(&mut replay, Path::new("elsewhere/one.sparksmith"), "")?;
    assert_eq!(
        replay.project().production.project_id,
        again.project().production.project_id,
        "the same project saved under the same file name reproduces its identity"
    );
    assert_eq!(engine.revision(), revision + 1, "no revision of its own");

    engine.undo()?;
    assert_eq!(engine.project().production.project_id.as_ref(), Some(&id));
    engine.redo()?;
    assert_eq!(engine.project().production.project_id.as_ref(), Some(&id));
    first_save(&mut engine, Path::new("copy/elsewhere.sparksmith"), "")?;
    assert_eq!(
        engine.project().production.project_id.as_ref(),
        Some(&id),
        "a copy keeps the identity it has"
    );
    Ok(())
}

/// The revision of `project`'s set with the drawings printed by `print`.
fn printed_revision(
    project: &Project,
    print: &mut dyn FnMut(&fabrication::DrawingData, &str) -> crate::Result<Vec<FabFile>>,
) -> Fallible<String> {
    Ok(fabrication::generate_printed(
        &ProductionSnapshot::resolve(project, None)?,
        &FabricationOptions::default(),
        &Default::default(),
        print,
    )?
    .identity
    .revision)
}

/// The revision is a function of the delivered files' bytes only: drawing
/// data that differs (here a waiver's reason, which only the drawing's
/// notes state) is the same release while the printed drawings are the
/// same bytes, and another release once they differ. Data no file prints,
/// such as the last bits of a computed coordinate, cannot change it.
#[test]
fn the_revision_is_a_digest_of_the_delivered_bytes_only() -> Fallible<()> {
    let project = with_id(Engine::showcase()?.project().clone(), A);
    let mut waived = project.clone();
    waived.production.waivers.push(Waiver {
        key: "board.acute_copper [{\"kind\":\"board\"}]".into(),
        reason: "Fab-confirmed".into(),
        accepted: Vec::new(),
        footprints: Vec::new(),
        given_for: None,
    });
    let file = |stem: &str, bytes: Vec<u8>| FabFile {
        name: format!("{stem}-drawing.pdf"),
        group: FileGroup::Drawing,
        description: "Drawing".into(),
        bytes,
    };
    let mut notes = Vec::new();
    let mut constant = |data: &fabrication::DrawingData, stem: &str| {
        notes.push(data.notes.join("\n"));
        Ok(vec![file(stem, b"the same drawing".to_vec())])
    };
    let same = (
        printed_revision(&project, &mut constant)?,
        printed_revision(&waived, &mut constant)?,
    );
    assert!(
        notes.iter().any(|n| n.contains("Fab-confirmed"))
            && notes.iter().any(|n| !n.contains("Fab-confirmed")),
        "the drawing data differs: {notes:?}"
    );
    assert_eq!(same.0, same.1, "the same delivered bytes, the same release");

    let mut printing = |data: &fabrication::DrawingData, stem: &str| {
        Ok(vec![file(stem, data.notes.join("\n").into_bytes())])
    };
    assert_ne!(
        printed_revision(&project, &mut printing)?,
        printed_revision(&waived, &mut printing)?,
        "a drawing that prints the change is another release"
    );

    // The printed drawings join the set, after the text files.
    let set = fabrication::generate_printed::<crate::Error>(
        &ProductionSnapshot::resolve(&project, None)?,
        &FabricationOptions::default(),
        &Default::default(),
        &mut |_: &fabrication::DrawingData, stem: &str| {
            Ok(vec![file(stem, b"the same drawing".to_vec())])
        },
    )?;
    assert!(set.files.iter().any(|f| f.name.ends_with("-drawing.pdf")));
    assert_eq!(set.identity.revision, same.0);
    Ok(())
}

#[test]
fn two_boards_sharing_project_id_never_share_a_fabrication_guid() -> Fallible<()> {
    let base = Engine::showcase()?.project().clone();
    let shared_project_id = "a215ce2c-c314-8cde-97d8-4f17a34d5cfb";

    let mut board_a = base.clone();
    board_a.production.project_id = Some(shared_project_id.into());
    board_a.production.board_id = None;

    let mut board_b = base;
    board_b.production.project_id = Some(shared_project_id.into());
    board_b.production.board_id = None;
    board_b.fabrication.pad_finish = PadFinish::Hasl;

    let id_a = identity(&set(&board_a)?)?;
    let id_b = identity(&set(&board_b)?)?;
    assert_ne!(
        id_a[1], shared_project_id,
        "unset board_id must never fall back to shared project_id"
    );
    assert_ne!(
        id_b[1], shared_project_id,
        "unset board_id must never fall back to shared project_id"
    );
    assert_ne!(
        id_a[1], id_b[1],
        "distinct boards sharing a project_id must produce distinct fabrication GUIDs"
    );

    // Explicit per-board UUIDs are used directly and stay distinct.
    board_a.production.board_id = Some(A.into());
    board_b.production.board_id = Some(B.into());
    assert_eq!(identity(&set(&board_a)?)?[1], A);
    assert_eq!(identity(&set(&board_b)?)?[1], B);
    Ok(())
}
