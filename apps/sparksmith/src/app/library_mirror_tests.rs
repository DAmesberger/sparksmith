//! The person's library sources in the app have one owner, the library
//! browser, which alone writes the settings. The assistant session (the
//! chat's calls and a plugin run's) works on a mirror of the browser's,
//! made again when they change; a folder a run creates or adds there is
//! handed to the browser, which saves it.
use super::super::ax_harness::{Ax, Fallible};
use crate::library_sources::LibrarySources;
use crate::shell::Workspace;
use serde_json::{Value, json};
use sparksmith_core::Engine;
use sparksmith_io::settings::{UserDirs, read_settings};

fn paths(reply: &Value) -> Vec<String> {
    reply["result"]["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["path"].as_str().map(str::to_owned))
        .collect()
}

/// A folder the person adds in the browser is one a run sees; a folder a
/// run creates is listed in the browser and in the settings file, and a
/// later save of the browser (a favourite) keeps it.
#[test]
fn the_browser_and_the_assistant_session_agree_on_the_person_s_folders() -> Fallible {
    let dir = tempfile::tempdir()?;
    let dirs = UserDirs {
        config: dir.path().join("config"),
        cache: dir.path().join("cache"),
    };
    let mut ax = Ax::with_sources(
        Engine::demo()?,
        Workspace::Pcb,
        LibrarySources::new(Some(dirs.clone())),
    )?;
    ax.app.assistant.data_dir = Some(dir.path().join("data"));

    // The person adds a folder in the browser: a run sees it.
    let theirs = dir.path().join("team");
    sparksmith_io::library_folder::create_folder(&theirs, "Team")?;
    ax.app.sources.add(theirs.clone())?;
    ax.app.sources.wait()?;
    ax.app.mirror_sources();
    let listed = ax
        .app
        .assistant
        .session
        .dispatch(json!({"command": "library.sources", "params": {}}));
    let canonical = |p: &std::path::Path| -> Fallible<String> {
        Ok(std::fs::canonicalize(p)?.display().to_string())
    };
    assert!(paths(&listed).contains(&canonical(&theirs)?), "{listed}");
    // And where their own library would be made.
    assert_eq!(
        listed["result"]["personal"],
        dir.path()
            .join("data")
            .join("My library")
            .display()
            .to_string()
    );

    // A run creates a folder on the mirror: the browser keeps it.
    let made = dir.path().join("made by a run");
    let created = ax.app.assistant.session.dispatch(json!({
        "command": "library.source.create",
        "params": {"path": made.display().to_string(), "name": "Made"}}));
    assert_eq!(created["ok"], true, "{created}");
    ax.app.adopt_sources();
    ax.app.sources.wait()?;
    let made = canonical(&made)?;
    let in_browser = |ax: &Ax| {
        ax.app
            .sources
            .mirrored()
            .1
            .sources
            .iter()
            .any(|s| s.path.display().to_string() == made)
    };
    assert!(in_browser(&ax), "the browser lists the run's folder");
    // A later save of the browser (a favourite) keeps it in the file.
    ax.app
        .sources
        .toggle_favourite(sparksmith_core::catalog::EntryKey::Library {
            library: sparksmith_core::ids::LibraryId(7),
            lineage: sparksmith_core::ids::SourceLineageId(8),
        });
    ax.app.sources.wait()?;
    let stored = read_settings(&dirs.settings_path())?;
    assert!(
        stored
            .sources
            .iter()
            .any(|s| s.path.display().to_string() == made),
        "{stored:?}"
    );
    assert_eq!(stored.sources.len(), 2, "theirs and the run's");

    // A call publishes a part into the run's folder: the browser reads
    // the folder again, so its entries show the part with no Rescan.
    let entries = |ax: &Ax| -> usize {
        ax.app
            .sources
            .sources()
            .iter()
            .filter(|v| v.setting.path.display().to_string() == made)
            .map(|v| match &v.status {
                crate::library_sources::Status::Ready { catalog, .. } => catalog.entries.len(),
                _ => 0,
            })
            .sum()
    };
    assert_eq!(entries(&ax), 0, "the new folder is empty");
    let library = created["result"]["created"]["library"].clone();
    let component = ax
        .app
        .engine
        .project()
        .library
        .latest_components()
        .first()
        .map(|c| (c.id, c.revision))
        .ok_or("the demo has a component")?;
    ax.app.mirror_sources();
    let host = ax.app.files.host_file();
    let (published, _) = ax
        .app
        .assistant
        .session
        .lend_file(&mut ax.app.engine, &host, |s| {
            let revision = s.engine().revision();
            s.dispatch(json!({"command": "library.publish_to_folder", "params": {
            "expected_revision": revision,
            "root": {"kind": "component", "id": component.0, "revision": component.1},
            "library": library}}))
        });
    assert_eq!(published["ok"], true, "{published}");
    ax.app.adopt_sources();
    ax.app.sources.wait()?;
    assert!(entries(&ax) > 0, "the browser shows what the run published");
    Ok(())
}
