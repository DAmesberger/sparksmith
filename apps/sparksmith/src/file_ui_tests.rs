//! Quitting with unsaved work, in headless egui frames with the real file
//! worker: the dialog, each answer, a quit during a save, and an exit that
//! nobody answered. Recovery snapshots go to a temporary folder.
use super::*;
use sparksmith_core::Operation;
use sparksmith_core::schematic::SchematicCommand;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const TITLE: &str = "Save changes before quitting?";

struct Harness {
    ctx: egui::Context,
    files: FileUi,
    engine: Engine,
    workspace: Option<crate::app::workspace::ProjectWorkspace>,
    dir: tempfile::TempDir,
    now: f64,
    effects: Vec<Effect>,
}

impl Harness {
    fn new() -> Fallible<Self> {
        Self::in_dir(tempfile::tempdir()?)
    }

    /// A session whose recovery folder is `dir`'s, as left by earlier ones.
    fn in_dir(dir: tempfile::TempDir) -> Fallible<Self> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let engine = Engine::demo()?;
        let files = FileUi::with_directory(
            &ctx,
            rfd::AsyncFileDialog::new(),
            &engine,
            dir.path().join("recovery"),
        );
        let mut harness = Self {
            ctx,
            files,
            engine,
            workspace: None,
            dir,
            now: 0.0,
            effects: Vec::new(),
        };
        // The worker's startup listing (an empty folder) arrives first.
        harness.frame(vec![]);
        Ok(harness)
    }

    /// One frame as the app runs it: file results, then the document, then
    /// the dialogs. Returns what it painted.
    fn frame(&mut self, events: Vec<egui::Event>) -> Vec<(String, egui::Pos2)> {
        let Self {
            ctx,
            files,
            engine,
            workspace,
            now,
            effects,
            ..
        } = self;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            time: Some(*now),
            events,
            ..Default::default()
        };
        let output = crate::test_frame::run(ctx, input, |ui| {
            let new_effects = files.tick(ui.ctx());
            if let Some(ws) = workspace.as_mut() {
                for eff in &new_effects {
                    if matches!(eff, Effect::Saved) {
                        ws.mark_all_saved(engine);
                    }
                }
            }
            effects.extend(new_effects);
            if let Some(ws) = workspace.as_mut() {
                ws.observe_active(engine);
                files.observe_workspace(engine, ws, *now);
            } else {
                files.observe(engine, *now);
            }
            files.dialogs(ui.ctx());
        });
        let mut painted = Vec::new();
        for shape in &output.shapes {
            texts(&shape.shape, &mut painted);
        }
        painted
    }

    /// Frames until `done` holds, waiting for the worker between them.
    fn until(&mut self, what: &str, mut done: impl FnMut(&Self) -> bool) -> Fallible {
        let deadline = std::time::Instant::now() + crate::app::ax_harness::PATIENCE;
        while std::time::Instant::now() < deadline {
            if done(self) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
            self.frame(vec![]);
        }
        Err(format!("timed out waiting for {what}").into())
    }

    /// Change the project, as an edit in any workspace would.
    fn edit(&mut self, name: &str) -> Fallible {
        self.engine.apply(
            self.engine.revision(),
            Operation::Schematic(SchematicCommand::RenameProject { name: name.into() }),
        )?;
        self.frame(vec![]);
        assert!(self.files.dirty());
        Ok(())
    }

    /// The painted texts once a newly opened dialog shows: egui lays a
    /// new window out invisibly in its first frame.
    fn shown(&mut self) -> Vec<(String, egui::Pos2)> {
        self.frame(vec![]);
        self.frame(vec![])
    }

    /// Click the dialog button labelled `label`.
    fn click(&mut self, label: &str) -> Fallible {
        let painted = self.shown();
        let at = painted
            .iter()
            .find(|(text, _)| text == label)
            .map(|(_, at)| *at)
            .ok_or_else(|| format!("no {label} button among {painted:?}"))?;
        self.frame(vec![
            egui::Event::PointerMoved(at),
            egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        self.frame(vec![egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        Ok(())
    }

    fn closed(&self) -> bool {
        self.effects.iter().any(|e| matches!(e, Effect::Close))
    }

    /// The project names this session's recovery folder holds.
    fn recoverable(&self) -> Fallible<Vec<String>> {
        self.recovery_files()?
            .into_iter()
            .filter(|p| {
                p.extension()
                    .is_some_and(|ext| ext == "sparksmith-recovery")
            })
            .map(|p| Ok(recovery::read(&p)?.document.project.name))
            .collect()
    }

    /// Every file in the recovery folder (none before it exists), empty
    /// session reservations too.
    fn recovery_files(&self) -> Fallible<Vec<PathBuf>> {
        let mut files = Vec::new();
        let entries = match std::fs::read_dir(self.dir.path().join("recovery")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(files),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            files.push(entry?.path());
        }
        Ok(files)
    }

    /// Wait for the background snapshot of the current edit (taken two
    /// seconds after the last change).
    fn snapshot(&mut self, name: &str) -> Fallible {
        self.now += 3.0;
        self.until("the recovery snapshot", |h| {
            h.recoverable().is_ok_and(|names| names == [name])
        })
    }
}

fn texts(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
    match shape {
        egui::Shape::Text(text) => out.push((
            text.galley.job.text.clone(),
            text.pos + text.galley.size() * 0.5,
        )),
        egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, out)),
        _ => {}
    }
}

fn shows(painted: &[(String, egui::Pos2)], text: &str) -> bool {
    painted.iter().any(|(t, _)| t == text)
}

/// A restored session has no file of its own yet: Save proposes the name
/// and folder of the file it was restored from, not "untitled" at home.
#[test]
fn save_after_a_restore_proposes_the_original_file() -> Fallible {
    let dir = tempfile::tempdir()?;
    let original = dir.path().join("prec").join("board.sparksmith");
    let engine = Engine::demo()?;
    RecoveryStore::new(&dir.path().join("recovery"))?.write(
        &EditorFile::from_document(engine.document()),
        Some(&original),
    )?;
    let mut h = Harness::in_dir(dir)?;
    h.until("the recovery question", |h| !h.files.recoveries.is_empty())?;
    h.click("Restore")?;
    h.until("the restored document", |h| {
        h.effects.iter().any(|e| {
            matches!(
                e,
                Effect::Replace {
                    recovered: true,
                    ..
                }
            )
        })
    })?;
    // The app adopts it as an unsaved document without a path.
    h.files.adopt(&h.engine, None, None, true)?;
    let (folder, name) = h.files.save_proposal();
    assert_eq!(Some(folder), original.parent());
    assert_eq!(name, "board.sparksmith");
    // Once the project has a file of its own, that one is proposed.
    let own = h.dir.path().join("own.sparksmith");
    h.files.adopt(&h.engine, Some(own), None, false)?;
    assert_eq!(h.files.save_proposal().1, "own.sparksmith");
    Ok(())
}

/// The worker restores a particular source version. Before the desktop
/// protects that copy in its own session, the source path is replaced.
#[test]
fn automatic_cleanup_after_restore_preserves_a_changed_source() -> Fallible {
    let dir = tempfile::tempdir()?;
    let folder = dir.path().join("recovery");
    let mut writer = RecoveryStore::new(&folder)?;
    writer.write(&Engine::demo()?.to_file(), None)?;
    let source = writer.path().ok_or("missing snapshot")?.to_owned();
    drop(writer);

    let mut h = Harness::in_dir(dir)?;
    h.until("the recovery question", |h| !h.files.recoveries.is_empty())?;
    h.click("Restore")?;
    h.until("the restored project", |h| !h.effects.is_empty())?;
    let Some(Effect::Replace {
        document,
        recovered: true,
        ..
    }) = h.effects.pop()
    else {
        return Err("expected the restored project".into());
    };
    h.engine.replace_document(*document)?;
    h.files.adopt(&h.engine, None, None, true)?;
    let mut newer = h.engine.to_file();
    newer.project.name = "Second project".into();
    let mut other = RecoveryStore::new(&folder)?;
    other.write(&newer, None)?;
    std::fs::copy(other.path().ok_or("missing other snapshot")?, &source)?;

    h.now += 3.0;
    h.until("the cleanup refusal", |h| {
        h.files.status.as_ref().is_some_and(|(level, text)| {
            *level == Level::Error && text.contains("snapshot changed")
        })
    })?;
    assert_eq!(recovery::read(&source)?.document, newer);
    let protected = h.recoverable()?;
    assert!(protected.contains(&h.engine.project().name));
    Ok(())
}

/// Nothing unsaved: quitting closes the window at once, with no dialog.
#[test]
fn quitting_a_saved_project_closes_without_asking() -> Fallible {
    let mut h = Harness::new()?;
    h.files.request(Action::Close);
    let painted = h.shown();
    assert!(!shows(&painted, TITLE));
    h.until("the close", Harness::closed)
}

/// Unsaved work asks Save, Don't Save or Cancel. Cancel leaves everything
/// as it was: the window stays, the work stays unsaved and its recovery
/// snapshot stays on disk.
#[test]
fn cancel_keeps_the_window_and_the_work() -> Fallible {
    let mut h = Harness::new()?;
    h.edit("Sensor board")?;
    h.snapshot("Sensor board")?;
    let revision = h.engine.revision();
    h.files.request(Action::Close);
    let painted = h.shown();
    for text in [TITLE, "Save", DONT_SAVE, "Cancel"] {
        assert!(shows(&painted, text), "{text} missing: {painted:?}");
    }
    h.click("Cancel")?;
    for _ in 0..5 {
        h.frame(vec![]);
    }
    assert!(!h.closed(), "Cancel closed the window");
    assert!(!shows(&h.shown(), TITLE), "the dialog stayed");
    assert!(h.files.dirty());
    assert_eq!(h.engine.revision(), revision);
    assert_eq!(h.engine.project().name, "Sensor board");
    assert_eq!(h.recoverable()?, ["Sensor board"]);
    // Asking again asks again.
    h.files.request(Action::Close);
    assert!(shows(&h.shown(), TITLE));
    Ok(())
}

/// Don't Save closes without saving and keeps no recovery copy, as in
/// Solidcraft: the next launch offers nothing to restore.
#[test]
fn dont_save_closes_and_removes_the_recovery_copy() -> Fallible {
    let mut h = Harness::new()?;
    h.edit("Sensor board")?;
    h.snapshot("Sensor board")?;
    h.files.request(Action::Close);
    h.click(DONT_SAVE)?;
    h.until("the close", Harness::closed)?;
    // Frames still run while the window closes; none brings a snapshot back.
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(5));
        h.frame(vec![]);
    }
    assert!(h.recoverable()?.is_empty());
    // The exit that follows keeps nothing either.
    assert_eq!(h.files.keep_for_recovery(&mut |_| {}), Ok(false));
    assert!(h.recoverable()?.is_empty());
    Ok(())
}

/// Save writes the project to its file, then closes.
#[test]
fn save_writes_the_file_then_closes() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("board.sparksmith");
    h.files.adopt(&h.engine, Some(path.clone()), None, false)?;
    h.edit("Saved on quit")?;
    h.files.request(Action::Close);
    h.click("Save")?;
    h.until("the close", Harness::closed)?;
    let saved = sparksmith_io::read_project(&path)?;
    assert_eq!(saved.project.name, "Saved on quit");
    assert!(!h.files.dirty());
    Ok(())
}

/// Quitting while a save is being written waits for it, then quits; it is
/// neither lost nor answered twice.
#[test]
fn quitting_during_a_save_quits_once_it_is_written() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("board.sparksmith");
    h.files.adopt(&h.engine, Some(path.clone()), None, false)?;
    h.edit("Written first")?;
    h.files.request(Action::Save);
    assert!(h.files.busy());
    h.files.request(Action::Close);
    h.until("the close", Harness::closed)?;
    assert_eq!(
        sparksmith_io::read_project(&path)?.project.name,
        "Written first"
    );
    Ok(())
}

/// What the app does with a first save's one effect; whether the save was
/// current.
fn take_first_save(h: &mut Harness) -> Fallible<bool> {
    let given = h
        .effects
        .iter()
        .position(|e| matches!(e, Effect::FirstSave { .. }));
    let Effect::FirstSave { given, saved } = h.effects.remove(given.ok_or("no first save")?) else {
        return Err("not a first save".into());
    };
    h.engine.adopt_first_save(&given);
    h.files.first_saved(&h.engine, saved);
    Ok(saved)
}

/// E2E run 4, finding 7: the first save of an Untitled project names it
/// after the file the save panel chose. The file holds that name and the
/// engine takes it. Saving changes neither undo nor redo (founder, 24
/// November 2026): no revision, no step, redo kept, and no undo or redo
/// takes the name back. A later save keeps the name.
#[test]
fn a_first_save_names_an_untitled_project_after_its_file() -> Fallible {
    let mut h = Harness::new()?;
    assert_eq!(h.engine.project().name, sparksmith_core::UNTITLED);
    let path = h.dir.path().join("usb-led-e2e.sparksmith");
    let titled = |title: &str| {
        Operation::Schematic(SchematicCommand::SetProperties {
            properties: sparksmith_core::model::ProjectProperties {
                title: title.into(),
                ..Default::default()
            },
        })
    };
    for title in ["One", "Two"] {
        h.engine.apply(h.engine.revision(), titled(title))?;
        h.frame(vec![]);
    }
    h.engine.undo()?;
    h.frame(vec![]);
    let revision = h.engine.revision();
    let steps = (h.engine.undo_step(), h.engine.redo_step());
    assert!(steps.0.is_some() && steps.1.is_some());
    // The save panel's answer, as `pick` sends it.
    let ticket = h.files.begin(Kind::Save, None).ok_or("no save started")?;
    h.files
        .event_sender
        .send(Event::Picked(ticket, Kind::Save, Some(path.clone())))?;
    h.until("the write", |h| !h.files.busy())?;
    assert!(take_first_save(&mut h)?, "the save was current");
    let file = sparksmith_io::read_project(&path)?;
    assert_eq!(file.project.name, "usb-led-e2e");
    assert_eq!(h.engine.to_file(), file, "the engine holds what it wrote");
    h.frame(vec![]);
    assert_eq!(h.engine.project().name, "usb-led-e2e");
    assert!(!h.files.dirty(), "the renamed project is the saved one");
    assert_eq!(h.files.path(), Some(path.as_path()));
    assert_eq!(h.engine.revision(), revision);
    assert_eq!((h.engine.undo_step(), h.engine.redo_step()), steps);
    h.until("the recovery copy cleared", |h| {
        h.recovery_files().is_ok_and(|files| files.is_empty())
    })?;
    h.engine.redo()?;
    h.frame(vec![]);
    assert_eq!(h.engine.project().properties.title, "Two");
    assert_eq!(h.engine.project().name, "usb-led-e2e");
    assert!(h.files.dirty());
    h.engine.undo()?;
    h.frame(vec![]);
    assert!(!h.files.dirty(), "undo returns to the saved content");
    h.engine.undo()?;
    h.frame(vec![]);
    assert_eq!(h.engine.project().name, "usb-led-e2e");
    assert!(h.files.dirty());
    h.engine.redo()?;
    h.frame(vec![]);
    assert!(!h.files.dirty(), "redo returns to the saved content");

    // Saving again under the file's path renames nothing.
    h.edit("Chosen name")?;
    h.files.request(Action::Save);
    h.until("the second write", |h| !h.files.busy())?;
    assert!(
        !h.effects
            .iter()
            .any(|e| matches!(e, Effect::FirstSave { .. }))
    );
    assert_eq!(
        sparksmith_io::read_project(&path)?.project.name,
        "Chosen name"
    );
    Ok(())
}

/// E2E run 6, finding 6: a project file written while the project was
/// still Untitled (a first save that did not finish) takes
/// its file's name at the next ⌘S; a name someone chose is kept.
#[test]
fn saving_an_untitled_project_under_its_file_names_it() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("blinkpad-imported.sparksmith");
    assert_eq!(h.engine.project().name, sparksmith_core::UNTITLED);
    // Opened from its file, as the app opens an imported project.
    h.files.adopt(&h.engine, Some(path.clone()), None, false)?;
    h.files.request(Action::Save);
    h.until("the write", |h| !h.files.busy())?;
    assert!(take_first_save(&mut h)?, "the save was current");
    assert_eq!(h.engine.project().name, "blinkpad-imported");
    assert_eq!(
        sparksmith_io::read_project(&path)?.project.name,
        "blinkpad-imported"
    );

    // A chosen name is not replaced by the file's.
    h.edit("My blinker")?;
    h.files.request(Action::Save);
    h.until("the second write", |h| !h.files.busy())?;
    assert!(
        !h.effects
            .iter()
            .any(|e| matches!(e, Effect::FirstSave { .. }))
    );
    assert_eq!(
        sparksmith_io::read_project(&path)?.project.name,
        "My blinker"
    );
    Ok(())
}

/// A save refused because another program has the file open: the project
/// stays unsaved, the dialog says so with the copy's name, Cancel leaves
/// the question it answered open, and Try again saves and removes the copy.
#[test]
fn a_save_another_program_blocks_is_tried_again() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("blocked.sparksmith");
    let copy = h.dir.path().join("blocked (unsaved 1).sparksmith");
    h.files.adopt(&h.engine, Some(path.clone()), None, false)?;
    h.edit("Blocked")?;
    sparksmith_io::write_project(&copy, &h.engine.to_file())?;
    let kept = sparksmith_io::UnsavedCopy {
        identity: sparksmith_io::open_project(&copy)?.1,
        path: copy.clone(),
    };
    let refuse = |h: &mut Harness| -> Fallible {
        let ticket = h
            .files
            .begin(Kind::Save, Some(Transition::New))
            .ok_or("no save started")?;
        let in_use = sparksmith_io::InUse {
            path: path.clone(),
            cause: "in use".into(),
            copy: Some(kept.clone()),
            copy_problem: None,
        };
        h.files.event_sender.send(Event::Written(
            ticket,
            path.clone(),
            Ok(Wrote::InUse(Box::new(in_use))),
        ))?;
        Ok(())
    };
    refuse(&mut h)?;
    let painted = h.shown();
    assert!(
        painted
            .iter()
            .any(|(text, _)| text.contains("blocked (unsaved 1).sparksmith")),
        "{painted:?}"
    );
    assert!(h.files.dirty() && h.files.prompting());
    h.click("Cancel")?;
    assert!(h.files.not_saved.is_none());
    assert_eq!(h.files.controller.prompt, Some(Transition::New));
    h.files.controller.prompt = None;

    refuse(&mut h)?;
    h.click("Try again")?;
    h.until("the write", |h| !h.files.busy())?;
    assert!(h.files.not_saved.is_none());
    assert_eq!(sparksmith_io::read_project(&path)?.project.name, "Blocked");
    assert!(!copy.exists());
    assert_eq!(h.files.controller.unsaved, None);
    Ok(())
}

/// GUI run 2, R2-G3: a file another program has locked is not waited for:
/// the save ends at once with the dialog, and Try again saves it once the
/// lock is gone.
#[cfg(unix)]
#[test]
fn a_locked_file_is_said_at_once() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("locked.sparksmith");
    sparksmith_io::write_project(&path, &h.engine.to_file())?;
    let (_, identity) = sparksmith_io::open_project(&path)?;
    h.files
        .adopt(&h.engine, Some(path.clone()), Some(identity), false)?;
    h.edit("Locked")?;
    let holder = std::fs::File::open(&path)?;
    holder.lock()?;
    h.files.request(Action::Save);
    h.until("the refusal", |h| h.files.not_saved.is_some())?;
    assert!(!h.files.saving() && h.files.dirty());
    assert_eq!(h.files.activity(), None);
    drop(holder);
    h.shown();
    h.click("Try again")?;
    h.until("the write", |h| !h.files.busy())?;
    assert_eq!(sparksmith_io::read_project(&path)?.project.name, "Locked");
    assert!(!h.dir.path().join("locked (unsaved 1).sparksmith").exists());
    Ok(())
}

/// GUI check 2, N2: a write-protected file is not replaced silently: the
/// dialog says so, Cancel leaves everything, and Replace replaces it, still
/// write-protected.
#[test]
fn a_write_protected_file_is_replaced_only_when_the_person_says_so() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("protected.sparksmith");
    sparksmith_io::write_project(&path, &h.engine.to_file())?;
    let (_, identity) = sparksmith_io::open_project(&path)?;
    let before = std::fs::read(&path)?;
    let writable = std::fs::metadata(&path)?.permissions();
    let mut protected = writable.clone();
    protected.set_readonly(true);
    std::fs::set_permissions(&path, protected.clone())?;
    h.files
        .adopt(&h.engine, Some(path.clone()), Some(identity), false)?;
    h.edit("Replaced")?;
    for choice in ["Cancel", "Replace"] {
        h.files.request(Action::Save);
        h.until("the refusal", |h| h.files.not_saved.is_some())?;
        assert!(h.files.dirty());
        assert_eq!(std::fs::read(&path)?, before);
        let painted = h.shown();
        assert!(
            painted
                .iter()
                .any(|(text, _)| text.contains("write-protected")),
            "{painted:?}"
        );
        h.click(choice)?;
        h.until("the answer", |h| !h.files.busy())?;
        assert!(h.files.not_saved.is_none());
    }
    assert_eq!(sparksmith_io::read_project(&path)?.project.name, "Replaced");
    assert!(!h.files.dirty());
    assert_eq!(std::fs::metadata(&path)?.permissions(), protected);
    std::fs::set_permissions(&path, writable)?;
    Ok(())
}

/// A PDF over a write-protected file is not written: Cancel leaves it, and
/// Replace writes it, still write-protected.
#[test]
fn a_write_protected_pdf_is_replaced_only_when_the_person_says_so() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("schematic.pdf");
    std::fs::write(&path, b"theirs")?;
    let writable = std::fs::metadata(&path)?.permissions();
    let mut protected = writable.clone();
    protected.set_readonly(true);
    std::fs::set_permissions(&path, protected.clone())?;
    for choice in ["Cancel", "Replace"] {
        let ticket = h
            .files
            .begin(Kind::SchematicPdf, None)
            .ok_or("no export started")?;
        let picked = Event::Picked(ticket, Kind::SchematicPdf, Some(path.clone()));
        h.files.event_sender.send(picked)?;
        h.until("the refusal", |h| h.files.not_saved.is_some())?;
        assert_eq!(std::fs::read(&path)?, b"theirs");
        let painted = h.shown();
        assert!(
            painted
                .iter()
                .any(|(text, _)| text == "The PDF was not written"),
            "{painted:?}"
        );
        h.click(choice)?;
        h.until("the answer", |h| !h.files.busy())?;
        assert!(h.files.not_saved.is_none());
    }
    assert!(std::fs::read(&path)?.starts_with(b"%PDF-"));
    assert_eq!(std::fs::metadata(&path)?.permissions(), protected);
    std::fs::set_permissions(&path, writable)?;
    Ok(())
}

/// GUI run 1, F20, and run 2, R2-G1: a name typed with its extension over a
/// save panel's proposal has it once; a file that exists is never taken
/// for the one the panel asked about.
#[test]
fn a_chosen_file_has_its_extension_once() -> Fallible {
    let dir = tempfile::tempdir()?;
    let chosen = |name: &str| chosen(dir.path().join(name));
    let at = |name: &str| dir.path().join(name);
    assert_eq!(chosen("a.sparksmith.sparksmith"), at("a.sparksmith"));
    assert_eq!(chosen("a.solidcraft.SOLIDCRAFT"), at("a.solidcraft"));
    for kept in ["a.sparksmith", "a.b.sparksmith", "a", ".sparksmith"] {
        assert_eq!(chosen(kept), at(kept));
    }
    std::fs::write(at("b.sparksmith"), b"")?;
    let twice = "b.sparksmith.sparksmith";
    assert_eq!(chosen(twice), at(twice), "not replaced unasked");
    std::fs::write(at("c.sparksmith.sparksmith"), b"")?;
    let twice = "c.sparksmith.sparksmith";
    assert_eq!(chosen(twice), at(twice), "the file the panel asked about");
    Ok(())
}

/// E2E run 6, finding 4: a save into a folder whose sync the system
/// refuses (macOS Documents; here a folder that may be written but not
/// opened) is a save: the project is no longer unsaved, the status says
/// Saved, and the recovery snapshot of the edit is cleared, so the next
/// launch does not offer to recover it.
#[cfg(unix)]
#[test]
fn a_save_into_a_folder_that_refuses_its_sync_is_saved() -> Fallible {
    use std::os::unix::fs::PermissionsExt;
    let mut h = Harness::new()?;
    let folder = h.dir.path().join("documents");
    std::fs::create_dir(&folder)?;
    let path = folder.join("blinker.sparksmith");
    h.files.adopt(&h.engine, Some(path.clone()), None, false)?;
    h.edit("Protected")?;
    h.snapshot("Protected")?;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o300))?;
    h.files.request(Action::Save);
    let saved = h.until("the write", |h| !h.files.busy());
    let status = h.files.take_status();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))?;
    saved?;
    assert!(!h.files.dirty(), "{status:?}");
    assert!(
        matches!(&status, Some((Level::Ok, text)) if text.starts_with("Saved")),
        "{status:?}"
    );
    h.until("the recovery cleared", |h| {
        h.recoverable().is_ok_and(|names| names.is_empty())
    })?;
    assert_eq!(
        sparksmith_io::read_project(&path)?.project.name,
        "Protected"
    );
    Ok(())
}

/// R7-4: a save says it runs from the request until its file is written,
/// so one the system holds (a permission prompt) is not silent.
#[test]
fn a_save_says_it_runs_until_it_is_written() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("board.sparksmith");
    h.files.adopt(&h.engine, Some(path.clone()), None, false)?;
    assert!(!h.files.saving());
    h.edit("Saving")?;
    h.files.request(Action::Save);
    assert!(h.files.saving());
    // E2E run 10, finding 4: a save the system holds past a few seconds
    // says so and names the file, and guesses at a permission prompt only
    // where there are any. The worker's answer is not read yet, so the save
    // is still running at these times.
    let (text, wake) = h.files.activity().ok_or("no activity while saving")?;
    assert_eq!(text, "Saving\u{2026}");
    assert!(wake.is_some_and(|w| w <= Duration::from_secs(3)));
    h.files.observe(&h.engine, 3.5);
    let (text, wake) = h.files.activity().ok_or("no activity while saving")?;
    let said = "Saving\u{2026} the system has not finished with board.sparksmith yet";
    assert!(text.starts_with(said), "{text}");
    assert_eq!(text.contains("permission"), cfg!(target_os = "macos"));
    assert_eq!(wake, None);
    h.until("the write", |h| !h.files.saving())?;
    assert_eq!(h.files.activity(), None);
    assert!(!h.files.dirty());
    assert_eq!(sparksmith_io::read_project(&path)?.project.name, "Saving");
    Ok(())
}

/// The system ending the app without asking (Dock › Quit on macOS, a
/// logout) keeps the latest edit for recovery, even one made less than
/// the snapshot delay before.
#[test]
fn an_unanswered_exit_keeps_the_latest_edit_for_recovery() -> Fallible {
    let mut h = Harness::new()?;
    h.edit("First")?;
    h.snapshot("First")?;
    h.edit("Latest")?;
    assert_eq!(h.files.keep_for_recovery(&mut |_| {}), Ok(true));
    assert_eq!(h.recoverable()?, ["Latest"]);
    Ok(())
}

/// The exit waits for a snapshot being written, however long, says so, and
/// then holds the latest edit; what the file worker still had to do does
/// not change it any more.
#[test]
fn an_exit_waits_for_a_held_snapshot_and_has_the_last_word() -> Fallible {
    let mut h = Harness::new()?;
    h.edit("First")?;
    h.snapshot("First")?;
    h.edit("Latest")?;
    let recovery = Arc::clone(&h.files.recovery);
    let (held, holding) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let store = recovery.lock();
        let _ = held.send(());
        let _ = released.recv();
        drop(store);
    });
    holding.recv()?;
    // Queued before the exit, run after it: an older snapshot and a removal.
    let ticket = h.files.controller.allocate()?;
    let older = Engine::demo()?.document().clone();
    h.files
        .send(Job::Recover(ticket.clone(), older, None, None));
    h.files.send(Job::ClearRecovery(ticket, false));
    let mut said = Vec::new();
    let kept = h.files.keep_for_recovery(&mut |text| {
        said.push(text.to_owned());
        let _ = release.send(());
    });
    holder.join().map_err(|_| "the holder panicked")?;
    // The worker may have run the queued jobs before this write or after.
    assert_eq!(kept, Ok(true));
    assert_eq!(said, ["Waiting for the recovery copy being written"]);
    let mut done = 0;
    while done < 2 {
        if matches!(h.files.receiver.recv()?, Event::Recovered(..)) {
            done += 1;
        }
    }
    assert_eq!(h.recoverable()?, ["Latest"]);
    Ok(())
}

/// A snapshot that cannot be written is an error with its reason, never a
/// silent loss.
#[test]
fn an_exit_that_cannot_keep_the_work_says_why() -> Fallible {
    let mut h = Harness::new()?;
    h.until("the recovery folder", |h| {
        h.dir.path().join("recovery").is_dir()
    })?;
    h.edit("Lost")?;
    std::fs::remove_dir_all(h.dir.path().join("recovery"))?;
    let kept = h.files.keep_for_recovery(&mut |_| {});
    assert!(kept.as_ref().is_err_and(|why| !why.is_empty()), "{kept:?}");
    assert!(h.files.dirty());
    Ok(())
}

/// Undo back to the saved content clears the unsaved state; redo away from
/// it sets it again. Nothing is asked on quit at the saved content.
#[test]
fn undo_to_the_saved_content_is_not_unsaved() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("board.sparksmith");
    h.files.adopt(&h.engine, Some(path), None, false)?;
    h.edit("Edited")?;
    h.engine.undo()?;
    h.frame(vec![]);
    assert!(!h.files.dirty(), "undo to the saved content");
    h.engine.redo()?;
    h.frame(vec![]);
    assert!(h.files.dirty(), "redo away from it");
    h.engine.undo()?;
    h.frame(vec![]);
    h.files.request(Action::Close);
    assert!(!shows(&h.shown(), TITLE));
    h.until("the close", Harness::closed)
}

/// Precision run finding 3: opening a published component for editing
/// drafts it, but the project is not unsaved until the draft is edited.
#[test]
fn an_unedited_draft_is_not_unsaved() -> Fallible {
    let mut h = Harness::new()?;
    // Start from a saved project without drafts.
    let ids: Vec<_> = h.engine.drafts().items.iter().map(|d| d.id).collect();
    for id in ids {
        h.engine.apply(
            h.engine.revision(),
            Operation::Library(sparksmith_core::LibraryCommand::DiscardDraft { id }),
        )?;
    }
    let path = h.dir.path().join("board.sparksmith");
    h.files.adopt(&h.engine, Some(path), None, false)?;
    h.frame(vec![]);
    assert!(!h.files.dirty());
    let published = h
        .engine
        .project()
        .library
        .latest_components()
        .into_iter()
        .find(|c| h.engine.drafts().get(c.id).is_none())
        .map(|c| sparksmith_core::ComponentRef::new(c.id, c.revision))
        .ok_or("a published component without a draft")?;
    let before = h.engine.revision();
    crate::part_editor::run(&mut h.engine, crate::part_editor::Request::Draft(published))?;
    assert!(h.engine.revision() > before, "the draft was created");
    h.frame(vec![]);
    assert!(!h.files.dirty(), "an unedited draft is not unsaved work");
    let mut draft = h
        .engine
        .drafts()
        .get(published.id)
        .cloned()
        .ok_or("no draft")?;
    draft.meta.name.push_str(" edited");
    h.engine.apply(
        h.engine.revision(),
        Operation::Library(sparksmith_core::LibraryCommand::Edit {
            edits: vec![sparksmith_core::library::DraftEdit {
                id: draft.id,
                meta: draft.meta,
                definition: draft.definition,
            }],
        }),
    )?;
    h.frame(vec![]);
    assert!(h.files.dirty(), "an edited draft is");
    Ok(())
}

/// A clean quit leaves no file of this session behind, not even the empty
/// reservation made at launch: after a project was opened, with Don't
/// Save, and with nothing to save.
#[test]
fn a_clean_quit_leaves_no_recovery_file() -> Fallible {
    for edit in [false, true] {
        let mut h = Harness::new()?;
        // The worker's store is ready (it makes the folder) at launch.
        h.until("the recovery folder", |h| {
            h.dir.path().join("recovery").is_dir()
        })?;
        assert_eq!(h.recovery_files()?, Vec::<PathBuf>::new(), "at launch");
        let path = h.dir.path().join("board.sparksmith");
        h.files.adopt(&h.engine, Some(path), None, false)?;
        h.frame(vec![]);
        if edit {
            h.edit("Discarded")?;
        }
        h.files.request(Action::Close);
        if edit {
            h.click(DONT_SAVE)?;
        }
        h.until("the close", Harness::closed)?;
        assert_eq!(h.files.keep_for_recovery(&mut |_| {}), Ok(false));
        assert_eq!(h.recovery_files()?, Vec::<PathBuf>::new(), "edit: {edit}");
    }
    Ok(())
}

/// Without a recovery folder (no home, a relative override) the app says
/// at startup that recovery is off, rather than keeping snapshots in a
/// temporary folder the system may empty.
#[test]
fn a_missing_recovery_folder_is_reported_at_startup() -> Fallible {
    let ctx = egui::Context::default();
    let engine = Engine::demo()?;
    let reason = sparksmith_io::settings::UserDirs::recovery_from_vars(|_| None)
        .err()
        .map(|e| e.to_string())
        .ok_or("no variables still found a recovery folder")?;
    let files = FileUi::with_recovery(&ctx, rfd::AsyncFileDialog::new(), &engine, Err(reason));
    let mut h = Harness {
        ctx,
        files,
        engine,
        workspace: None,
        dir: tempfile::tempdir()?,
        now: 0.0,
        effects: Vec::new(),
    };
    h.until("the startup report", |h| h.files.status.is_some())?;
    let (level, text) = h.files.take_status().ok_or("no status")?;
    assert_eq!(level, Level::Error);
    assert!(
        text.starts_with("Recovery unavailable: no recovery directory")
            && text.contains("not kept"),
        "{text}"
    );
    assert!(h.files.recoveries.is_empty());
    Ok(())
}

/// More sessions than a listing reads: the newest are offered, the
/// question says how many older ones it left out, and one button discards
/// exactly those.
#[test]
fn older_sessions_past_the_limit_are_named_and_discardable() -> Fallible {
    let dir = tempfile::tempdir()?;
    let folder = dir.path().join("recovery");
    let mut store = RecoveryStore::new(&folder)?;
    store.write(&EditorFile::from_document(Engine::demo()?.document()), None)?;
    let first = store.path().ok_or("no snapshot")?.to_path_buf();
    let base = std::time::SystemTime::now() - Duration::from_secs(100_000);
    let mut paths = Vec::new();
    for n in 0..recovery::MAX_ENTRIES + 3 {
        let path = folder.join(format!("session-n{n:04}.sparksmith-recovery"));
        std::fs::copy(&first, &path)?;
        std::fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(base + Duration::from_secs(n as u64 * 10))?;
        paths.push(path);
    }
    store.remove_own()?;
    let mut h = Harness::in_dir(dir)?;
    h.until("the recovery question", |h| !h.files.recoveries.is_empty())?;
    assert_eq!(h.files.recoveries.len(), recovery::MAX_ENTRIES);
    assert_eq!(h.files.older_recoveries.len(), 3);
    assert!(shows(&h.shown(), &older_sessions_note(3)));
    h.click(DISCARD_OLDER)?;
    // Two-step confirmation: first click reveals Confirm discard older without deleting yet.
    assert_eq!(h.files.older_recoveries.len(), 3);
    h.click("Confirm discard older")?;
    h.until("the older sessions discarded", |h| {
        h.files.older_recoveries.is_empty() && !h.files.recovery_choice_pending
    })?;
    for path in &paths[..3] {
        assert!(!path.exists(), "{}", path.display());
    }
    assert!(paths[3..].iter().all(|p| p.exists()));
    assert_eq!(
        h.files.recoveries.len(),
        recovery::MAX_ENTRIES,
        "still offered"
    );
    Ok(())
}

/// Review finding 9 in the window: another window (or the CLI) saved the
/// project after it was opened here. Save keeps both versions: the file
/// as the other writer left it, and this window's document in a new file
/// beside it, which is the window's file from then on.
#[test]
fn a_save_after_another_writer_keeps_both_versions() -> Fallible {
    let mut h = Harness::new()?;
    let path = h.dir.path().join("board.sparksmith");
    sparksmith_io::write_project(&path, &h.engine.to_file())?;
    let (_, identity) = sparksmith_io::open_project(&path)?;
    h.files
        .adopt(&h.engine, Some(path.clone()), Some(identity), false)?;
    let mut other = Engine::demo()?;
    other.apply(
        other.revision(),
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "Other window".into(),
        }),
    )?;
    sparksmith_io::write_project(&path, &other.to_file())?;
    h.edit("This window")?;
    h.files.request(Action::Save);
    h.until("the save", |h| !h.files.busy())?;
    let kept = h.dir.path().join("board (conflict 1).sparksmith");
    assert_eq!(
        sparksmith_io::read_project(&path)?.project.name,
        "Other window"
    );
    assert_eq!(
        sparksmith_io::read_project(&kept)?.project.name,
        "This window"
    );
    assert_eq!(h.files.path(), Some(kept.as_path()));
    assert!(!h.files.dirty());
    let status = h.files.take_status();
    assert!(
        matches!(&status, Some((Level::Warning, text)) if text.contains("changed on disk")),
        "{status:?}"
    );
    // The next save goes to the kept file and leaves the other alone.
    h.edit("This window, later")?;
    h.files.request(Action::Save);
    h.until("the second save", |h| !h.files.busy())?;
    assert_eq!(
        sparksmith_io::read_project(&kept)?.project.name,
        "This window, later"
    );
    assert_eq!(
        sparksmith_io::read_project(&path)?.project.name,
        "Other window"
    );
    Ok(())
}

/// Crash recovery cadence: edits every half second never leave two quiet
/// seconds, yet a snapshot is taken once the maximum interval since the
/// first unkept edit has passed. The clock is the test's.
#[test]
fn continuous_editing_is_snapshotted_within_the_maximum_interval() -> Fallible {
    let mut h = Harness::new()?;
    let mut n = 0;
    while h.now < MAX_SNAPSHOT_INTERVAL - 0.5 {
        h.now += 0.5;
        n += 1;
        h.edit(&format!("Edit {n}"))?;
        assert!(
            h.recovery_files()?.is_empty(),
            "no snapshot yet at {}",
            h.now
        );
    }
    h.now += 1.0;
    n += 1;
    h.edit(&format!("Edit {n}"))?;
    let name = format!("Edit {n}");
    // The clock stands still now: only the maximum interval can be due.
    h.until("a snapshot during continuous editing", |h| {
        h.recoverable().is_ok_and(|names| names == [name.as_str()])
    })?;
    Ok(())
}

/// Run 4, A25: Restore reads the file the session was saved from, so the
/// app can make the recovery one undo step over it; a session whose file
/// is gone carries none.
#[test]
fn a_restore_carries_the_file_it_was_saved_from() -> Fallible {
    for exists in [true, false] {
        let dir = tempfile::tempdir()?;
        let original = dir.path().join("board.sparksmith");
        let saved = Engine::demo()?.to_file();
        if exists {
            sparksmith_io::persistence::write_project(&original, &saved)?;
        }
        let mut recovered = saved.clone();
        recovered.project.name = "Recovered".into();
        RecoveryStore::new(&dir.path().join("recovery"))?.write(&recovered, Some(&original))?;
        let mut h = Harness::in_dir(dir)?;
        h.until("the recovery question", |h| !h.files.recoveries.is_empty())?;
        h.click("Restore")?;
        h.until("the restored project", |h| !h.effects.is_empty())?;
        let Some(Effect::Replace {
            document,
            recovered: true,
            saved: carried,
            ..
        }) = h.effects.pop()
        else {
            return Err("expected the restored project".into());
        };
        assert_eq!(document.project.name, "Recovered");
        assert_eq!(
            carried.map(|s| s.project.name),
            exists.then(|| saved.project.name.clone())
        );
    }
    Ok(())
}

/// A quit the system asks for (macOS Dock › Quit, a logout) goes through
/// the same question as ⌘Q, and the system is told the person's answer
/// once it is known: Cancel keeps the app running; Don't Save, or nothing
/// unsaved, ends it once the window closes (src/system_quit.rs).
#[test]
fn a_system_quit_is_answered_with_the_persons_answer() -> Fallible {
    use crate::system_quit::{Pending, Quitting};
    let mut h = Harness::new()?;
    h.edit("Sensor board")?;
    let mut pending = Pending::default();
    // One frame of the app: the system's answer, if this frame decides it.
    let follow = |h: &mut Harness, pending: &mut Pending| {
        h.frame(vec![]);
        pending.follow(h.files.quitting())
    };
    assert!(pending.asked());
    h.files.request(Action::Close);
    assert_eq!(h.files.quitting(), Quitting::Asking);
    assert!(shows(&h.shown(), TITLE), "the ⌘Q question");
    assert_eq!(follow(&mut h, &mut pending), None, "waits for the answer");
    h.click("Cancel")?;
    assert_eq!(follow(&mut h, &mut pending), Some(false), "the app stays");
    assert!(!h.closed());

    // Asked again: Don't Save ends the app once the window closes.
    assert!(pending.asked());
    h.files.request(Action::Close);
    h.click(DONT_SAVE)?;
    let mut answer = None;
    h.until("the close", |h| h.closed())?;
    for _ in 0..3 {
        answer = answer.or(follow(&mut h, &mut pending));
    }
    assert_eq!(answer, Some(true));
    assert_eq!(h.files.quitting(), Quitting::Closed);
    Ok(())
}

/// Nothing unsaved: a system quit asks nothing and ends the app once the
/// window closes.
#[test]
fn a_system_quit_with_nothing_unsaved_ends_the_app() -> Fallible {
    use crate::system_quit::{Pending, Quitting};
    let mut h = Harness::new()?;
    let mut pending = Pending::default();
    assert!(pending.asked());
    h.files.request(Action::Close);
    assert_ne!(h.files.quitting(), Quitting::No);
    let mut answer = pending.follow(h.files.quitting());
    h.until("the answer", |h| {
        h.closed() && h.files.quitting() == Quitting::Closed
    })?;
    answer = answer.or(pending.follow(h.files.quitting()));
    assert_eq!(answer, Some(true));
    assert!(!shows(&h.shown(), TITLE));
    Ok(())
}

/// F4 Save as Folder (Git) writes a git-friendly `.sparksmith/` directory tree
/// and switches the active document path to the folder; Share as Single File
/// writes a deterministic F3 ZIP copy without disturbing the folder path.
#[test]
fn save_as_folder_switches_active_path_and_share_zip_preserves_it() -> Fallible {
    let mut h = Harness::new()?;
    h.edit("Folder Board")?;
    let folder_path = h.dir.path().join("folder_board.sparksmith");
    h.files.save_as_folder_to(folder_path.clone());
    h.until("folder save", |h| !h.files.busy())?;

    assert!(folder_path.is_dir(), "expected F4 folder on disk");
    assert_eq!(
        h.files.path(),
        Some(folder_path.as_path()),
        "active document path switches to the saved folder"
    );
    assert!(!h.files.dirty(), "folder save clears dirty flag");
    assert_eq!(
        sparksmith_io::read_project(&folder_path)?.project.name,
        "Folder Board"
    );

    let zip_path = h.dir.path().join("shared_copy.sparksmith");
    h.files.share_zip_to(zip_path.clone());
    h.until("share zip", |h| !h.files.busy())?;

    assert!(zip_path.is_file(), "expected single-file ZIP on disk");
    assert_eq!(
        h.files.path(),
        Some(folder_path.as_path()),
        "Share as Single File must not disturb the active folder working path"
    );
    assert_eq!(
        sparksmith_io::read_project(&zip_path)?.project.name,
        "Folder Board"
    );
    Ok(())
}

/// Beta.2 QA S1-01: Save as Folder takes the plain folder name a person
/// types in its panel ("folder-copy") and saves it as
/// `folder-copy.sparksmith` instead of refusing the name.
#[test]
fn save_as_folder_appends_the_project_extension_to_a_plain_name() -> Fallible {
    let mut h = Harness::new()?;
    h.edit("Folder Copy")?;
    let typed = h.dir.path().join("folder-copy");
    let saved = h.dir.path().join("folder-copy.sparksmith");
    let ticket = h
        .files
        .begin(Kind::SaveAsFolder, None)
        .ok_or("no save started")?;
    h.files.event_sender.send(Event::Picked(
        ticket,
        Kind::SaveAsFolder,
        Some(typed.clone()),
    ))?;
    h.until("the folder save", |h| !h.files.busy())?;
    let status = h.files.take_status();
    assert!(
        matches!(&status, Some((Level::Ok, text)) if text.starts_with("Saved folder")),
        "{status:?}"
    );
    assert!(saved.is_dir(), "the folder project carries its extension");
    assert!(!typed.exists(), "nothing is written under the bare name");
    assert_eq!(h.files.path(), Some(saved.as_path()));
    assert_eq!(
        sparksmith_io::read_project(&saved)?.project.name,
        "Folder Copy"
    );
    Ok(())
}

/// Wave 0A regression: Desktop FileUi open -> rename -> Save -> Save twice ->
/// Save as Folder -> Share ZIP -> crash recovery + Restore -> Save preserves
/// `[sensor, main]` manifest order, per-board titles, and every untouched
/// `boards/main/**` file byte-for-byte.
#[test]
fn multiboard_desktop_save_folder_share_and_recovery_preserve_sibling_boards() -> Fallible {
    use sparksmith_core::format::{
        BoardManifestEntry, LoadMode, MANIFEST_PATH, active_board_id, decode_tree, encode_tree,
        encode_tree_with_board_id,
    };

    let mut main_file = Engine::demo()?.to_file();
    main_file.project.name = "Desktop Multi".into();
    main_file.project.production.project_id = Some("dddddddd-dddd-4ddd-8ddd-dddddddddddd".into());
    main_file.project.properties.title = "main unique title".into();
    let mut sensor_file = Engine::demo()?.to_file();
    sensor_file.project.name = "Desktop Multi".into();
    sensor_file.project.production.project_id = Some("dddddddd-dddd-4ddd-8ddd-dddddddddddd".into());
    sensor_file.project.properties.title = "sensor unique title".into();

    let main_tree = encode_tree_with_board_id(&main_file, "main")?;
    let sensor_tree = encode_tree_with_board_id(&sensor_file, "sensor")?;
    let mut combined = sensor_tree.clone();
    for (p, b) in main_tree.iter() {
        if p.starts_with("boards/main/") {
            combined.insert(p, b.clone())?;
        }
    }
    let mut manifest: serde_json::Value =
        serde_json::from_slice(combined.get(MANIFEST_PATH).ok_or("manifest")?.as_slice())?;
    manifest["boards"] = serde_json::json!([
        BoardManifestEntry {
            id: "sensor".into(),
            name: "Sensor".into(),
            path: "boards/sensor".into(),
        },
        BoardManifestEntry {
            id: "main".into(),
            name: "Main".into(),
            path: "boards/main".into(),
        },
    ]);
    if let Some(obj) = manifest.as_object_mut() {
        obj.remove("format");
        obj.remove("version");
    }
    let mbytes = sparksmith_core::format::layout::write_document(
        &sparksmith_core::format::records::PROJECT_MANIFEST,
        sparksmith_core::format::FILE_VERSION,
        &manifest,
    )?;
    combined.insert_text(MANIFEST_PATH, mbytes)?;

    let seed = decode_tree(&combined, LoadMode::Full)?;
    let before_tree = encode_tree(&seed)?;

    let assert_preserved = |path: &Path, expected_name: &str| -> Fallible {
        let reopened = sparksmith_io::read_project(path)?;
        assert_eq!(reopened.project.name, expected_name);
        assert_eq!(active_board_id(&reopened), "sensor");
        let after = encode_tree(&reopened)?;
        let m: serde_json::Value =
            serde_json::from_slice(after.get(MANIFEST_PATH).ok_or("manifest")?.as_slice())?;
        assert_eq!(m["boards"], manifest["boards"]);
        for slug in ["sensor", "main"] {
            let p = format!("boards/{slug}/properties.json");
            let props: serde_json::Value =
                serde_json::from_slice(after.get(&p).ok_or("props")?.as_slice())?;
            assert_eq!(props["title"], format!("{slug} unique title"));
        }
        for (p, before_bytes) in before_tree.iter() {
            if p.starts_with("boards/main/") {
                assert_eq!(
                    after.get(p).map(|b| b.as_slice()),
                    Some(before_bytes.as_slice()),
                    "untouched sibling {p} changed"
                );
            }
        }
        Ok(())
    };

    let dir = tempfile::tempdir()?;
    let zip_path = dir.path().join("sensor-first.sparksmith");
    sparksmith_io::write_project(&zip_path, &seed)?;

    let mut h = Harness::in_dir(dir)?;
    // Open sensor-first multi-board file through FileUi.
    h.files.request(Action::OpenPath(zip_path.clone()));
    h.until("open sensor-first", |h| !h.effects.is_empty())?;
    let Some(Effect::ReplaceMultiBoard {
        multi,
        active_board_id,
        path,
        identity,
        recovered,
        ..
    }) = h.effects.pop()
    else {
        return Err("expected ReplaceMultiBoard effect on open".into());
    };
    let dk_estimates = h.engine.project().stackup.dk_estimates.0.clone();
    let (ws, next_engine) = crate::app::workspace::ProjectWorkspace::from_multi_board(
        *multi,
        active_board_id.as_deref(),
        recovered,
        h.engine.context().cloned(),
        &dk_estimates,
    )?;
    h.engine = next_engine;
    h.workspace = Some(ws);
    h.files.adopt(&h.engine, path, identity, false)?;

    // Edit (rename project) and Save in place twice.
    h.edit("Desktop Renamed 1")?;
    h.files.request(Action::Save);
    h.until("save 1", |h| !h.files.busy() && !h.files.dirty())?;
    assert_preserved(&zip_path, "Desktop Renamed 1")?;

    h.edit("Desktop Renamed 2")?;
    h.files.request(Action::Save);
    h.until("save 2", |h| !h.files.busy() && !h.files.dirty())?;
    assert_preserved(&zip_path, "Desktop Renamed 2")?;

    // Save as Folder + Share ZIP copy.
    let folder_path = h.dir.path().join("sensor-first-folder.sparksmith");
    h.files.save_as_folder_to(folder_path.clone());
    h.until("save as folder", |h| !h.files.busy())?;
    assert_preserved(&folder_path, "Desktop Renamed 2")?;

    let shared_zip = h.dir.path().join("sensor-first-shared.sparksmith");
    h.files.share_zip_to(shared_zip.clone());
    h.until("share zip", |h| !h.files.busy())?;
    assert_preserved(&shared_zip, "Desktop Renamed 2")?;

    // Unsaved edit -> crash recovery snapshot -> Restore in a fresh Harness -> Save.
    h.edit("Desktop Unsaved Crash")?;
    assert!(h.files.keep_for_recovery(&mut |_| {})?);
    let rec_dir = h.dir.path().join("recovery");
    let listing = recovery::list(&rec_dir)?;
    assert_eq!(listing.entries.len(), 1);
    let (record, _snap) = recovery::restore_multi_board(&rec_dir, &listing.entries[0].snapshot)?;
    let recovered_path = h.dir.path().join("sensor-first-recovered.sparksmith");
    sparksmith_io::write_multi_board_project(&recovered_path, &record.multi)?;
    assert_preserved(&recovered_path, "Desktop Unsaved Crash")?;
    Ok(())
}

/// The extension is added once and never over a project that exists: a
/// name whose extended form is taken is kept, so the save refuses it
/// rather than replacing a project the panel never asked about.
#[test]
fn a_plain_project_name_gets_its_extension_once() -> Fallible {
    let dir = tempfile::tempdir()?;
    let at = |name: &str| dir.path().join(name);
    assert_eq!(with_project_extension(at("a")), at("a.sparksmith"));
    assert_eq!(with_project_extension(at("a.v2")), at("a.v2.sparksmith"));
    assert_eq!(
        with_project_extension(at("a.sparksmith")),
        at("a.sparksmith")
    );
    assert_eq!(
        with_project_extension(at("A.SPARKSMITH")),
        at("A.SPARKSMITH")
    );
    std::fs::create_dir(at("taken.sparksmith"))?;
    assert_eq!(with_project_extension(at("taken")), at("taken"));
    Ok(())
}

fn write_two_board_project(
    path: &Path,
    project_name: &str,
    main_title: &str,
    sensor_title: &str,
    use_showcase: bool,
) -> Fallible {
    use sparksmith_core::format::{BoardManifestEntry, MultiBoardFile};

    let mut main_file = if use_showcase {
        Engine::showcase()?.to_file()
    } else {
        Engine::demo()?.to_file()
    };
    main_file.project.name = project_name.into();
    main_file.project.properties.title = main_title.into();
    main_file.project.production.board_id = Some("11111111-1111-4111-8111-111111111111".into());

    let mut sensor_file = if use_showcase {
        Engine::showcase()?.to_file()
    } else {
        Engine::demo()?.to_file()
    };
    sensor_file.project.name = project_name.into();
    sensor_file.project.properties.title = sensor_title.into();
    sensor_file.project.production.board_id = Some("22222222-2222-4222-8222-222222222222".into());
    sensor_file.project.library = main_file.project.library.clone();
    sensor_file.drafts = main_file.drafts.clone();

    let mut boards = std::collections::BTreeMap::new();
    boards.insert("main".to_owned(), main_file.clone());
    boards.insert("sensor".to_owned(), sensor_file);

    let multi = MultiBoardFile {
        version: sparksmith_core::format::FILE_VERSION,
        kind: sparksmith_core::format::ProjectKind::Project,
        name: project_name.into(),
        project_id: main_file.project.production.project_id.clone(),
        min_reader_version: sparksmith_core::format::FILE_VERSION,
        required_features: Vec::new(),
        material_table: main_file.project.material_table,
        next_definition_id: main_file.project.next_definition_id,
        library: main_file.project.library,
        drafts: main_file.drafts,
        board_entries: vec![
            BoardManifestEntry {
                id: "main".into(),
                name: main_title.into(),
                path: "boards/main".into(),
            },
            BoardManifestEntry {
                id: "sensor".into(),
                name: sensor_title.into(),
                path: "boards/sensor".into(),
            },
        ],
        boards,
        assemblies: Vec::new(),
        mechanical: Vec::new(),
        extensions: std::collections::BTreeMap::new(),
        extra_entries: std::collections::BTreeMap::new(),
    };
    sparksmith_io::write_multi_board_project(path, &multi)?;
    Ok(())
}

fn open_multi_project_in_harness(h: &mut Harness, file_path: &Path) -> Fallible {
    h.effects.clear();
    h.files.request(Action::OpenPath(file_path.to_path_buf()));
    h.until("open multi-board project", |h| !h.effects.is_empty())?;
    let Some(Effect::ReplaceMultiBoard {
        multi,
        active_board_id,
        path,
        identity,
        recovered,
        ..
    }) = h.effects.pop()
    else {
        return Err("expected ReplaceMultiBoard effect on open".into());
    };
    let dk_estimates = h.engine.project().stackup.dk_estimates.0.clone();
    let (ws, next_engine) = crate::app::workspace::ProjectWorkspace::from_multi_board(
        *multi,
        active_board_id.as_deref(),
        recovered,
        h.engine.context().cloned(),
        &dk_estimates,
    )?;
    h.engine = next_engine;
    h.workspace = Some(ws);
    h.files.adopt(&h.engine, path, identity, recovered)?;
    if let Some(ws) = h.workspace.as_ref() {
        h.files.observe_workspace(&h.engine, ws, h.now);
    }
    Ok(())
}

/// Regression for spec.md §2 bullet 1:
/// Opening Project A and Project B in succession with identical board IDs and
/// distinct titles must never reuse A's cached multi-board snapshot on Save As,
/// Share ZIP, or crash recovery of B.
#[test]
fn consecutive_projects_with_identical_board_ids_never_reuse_prior_snapshot() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path_a = dir.path().join("project-a.sparksmith");
    let path_b = dir.path().join("project-b.sparksmith");
    let path_c = dir.path().join("project-b-save-as.sparksmith");
    let path_share = dir.path().join("project-b-share.sparksmith");

    write_two_board_project(&path_a, "Project A", "Alpha Main", "Alpha Sensor", false)?;
    write_two_board_project(&path_b, "Project B", "Beta Main", "Beta Sensor", false)?;

    let mut h = Harness::in_dir(dir)?;
    open_multi_project_in_harness(&mut h, &path_a)?;
    open_multi_project_in_harness(&mut h, &path_b)?;

    // Immediately Save As B to a 3rd path without any intervening edit!
    h.files.save_as_to(path_c.clone());
    h.until("save as project B", |h| !h.files.busy())?;
    let (saved_c, _) = sparksmith_io::open_multi_board_project(&path_c)?;
    assert_eq!(saved_c.name, "Project B");
    assert_eq!(
        saved_c
            .board("main")
            .ok_or("main")?
            .project
            .properties
            .title,
        "Beta Main"
    );
    assert_eq!(
        saved_c
            .board("sensor")
            .ok_or("sensor")?
            .project
            .properties
            .title,
        "Beta Sensor"
    );

    // Share ZIP must also contain Project B, never Project A.
    h.files.share_zip_to(path_share.clone());
    h.until("share zip project B", |h| !h.files.busy())?;
    let (shared, _) = sparksmith_io::open_multi_board_project(&path_share)?;
    assert_eq!(shared.name, "Project B");
    assert_eq!(
        shared
            .board("sensor")
            .ok_or("sensor")?
            .project
            .properties
            .title,
        "Beta Sensor"
    );

    // Recovery after an edit on B must also capture Project B's boards (never A's).
    h.edit("Project B Edited")?;
    assert!(h.files.keep_for_recovery(&mut |_| {})?);
    let rec_dir = h.dir.path().join("recovery");
    let listing = recovery::list(&rec_dir)?;
    let (rec, _) = recovery::restore_multi_board(&rec_dir, &listing.entries[0].snapshot)?;
    assert_eq!(rec.multi.name, "Project B Edited");
    assert_eq!(
        rec.multi
            .board("sensor")
            .ok_or("sensor")?
            .project
            .properties
            .title,
        "Beta Sensor"
    );
    Ok(())
}

/// Regression for spec.md §2 bullet 2:
/// Renaming or editing an inactive board while a save is in flight advances
/// `workspace_generation`, so save completion must NOT mark the workspace clean!
#[test]
fn mid_save_inactive_board_rename_keeps_workspace_dirty() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("mid-save.sparksmith");
    write_two_board_project(&path, "Dual", "Main", "Sensor", false)?;

    let mut h = Harness::in_dir(dir)?;
    open_multi_project_in_harness(&mut h, &path)?;

    // Capture a Save ticket at the current stamp (simulating a delayed save in flight).
    let ticket = h
        .files
        .begin(Kind::Save, None)
        .ok_or("expected save ticket")?;

    // Mid-save: rename the INACTIVE board `sensor` (active board revision does NOT change!).
    if let Some(ws) = h.workspace.as_mut() {
        ws.rename_board("sensor", "Sensor Renamed Mid-Save", None)?;
    }
    h.frame(vec![]);
    assert!(h.files.dirty(), "mid-save rename must mark workspace dirty");

    // Delayed save finishes for the earlier ticket -> must NOT mark clean or emit Effect::Saved!
    let saved_doc = SavedDocument {
        identity: DiskIdentity(sparksmith_core::ids::ContentHash([9; 32])),
        document: h.engine.document().clone(),
        first: FirstSave::default(),
    };
    h.effects.clear();
    h.files.receive(Event::Written(
        ticket,
        path,
        Ok(Wrote::Saved(Box::new(saved_doc))),
    ));
    assert!(
        !h.effects.iter().any(|e| matches!(e, Effect::Saved)),
        "stale save completion must NOT emit Effect::Saved"
    );
    assert!(
        h.files.dirty(),
        "workspace must remain dirty after stale save finishes"
    );
    assert!(
        h.workspace
            .as_ref()
            .is_some_and(|ws| ws.is_any_dirty(&h.engine)),
        "workspace structural dirty bit must remain set"
    );
    Ok(())
}

/// Regression for spec.md §2 bullet 3:
/// Removing the only inactive board in a clean 2-board project must keep the
/// dirty indicator true and retain the multi-board writer until Save commits
/// the 1 surviving board cleanly.
#[test]
fn removing_only_inactive_board_stays_dirty_and_saves_sole_survivor() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("two-to-one.sparksmith");
    write_two_board_project(&path, "TwoToOne", "Main", "Sensor", false)?;

    let mut h = Harness::in_dir(dir)?;
    open_multi_project_in_harness(&mut h, &path)?;
    assert!(!h.files.dirty());

    // Remove the inactive `sensor` board (leaving only `main`).
    if let Some(ws) = h.workspace.as_mut() {
        let _ = ws.remove_board(
            "sensor",
            &mut h.engine,
            crate::app::workspace::BoardViewState::default(),
        )?;
    }
    h.frame(vec![]);
    assert!(
        h.files.dirty(),
        "removing the only inactive board must keep dirty indicator true"
    );

    // Save and verify the persisted file holds strictly the 1 surviving board!
    h.files.request(Action::Save);
    h.until("save surviving board", |h| {
        !h.files.busy() && !h.files.dirty()
    })?;
    let (reopened, _) = sparksmith_io::open_multi_board_project(&path)?;
    assert_eq!(reopened.board_ids(), vec!["main"]);
    Ok(())
}

/// Regression for VM-reproduced bug:
/// Opening a freshly saved 2-board `.sparksmith` file (even one whose stale
/// copper fills refill immediately on open) must stay clean with zero unsaved
/// dot and zero "Save changes?" prompt on Ctrl+O (`Action::Open`).
#[test]
fn freshly_opened_unedited_two_board_file_stays_clean_after_fill_refill() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("clean-two-board.sparksmith");
    write_two_board_project(&path, "CleanDual", "Main", "Sensor", true)?;

    let mut h = Harness::in_dir(dir)?;
    open_multi_project_in_harness(&mut h, &path)?;

    // Simulate background fill refill bumping Engine::revision() without changing content_revision().
    let before = h.engine.revision();
    let refilled = h.engine.refill_stale()?;
    assert!(
        refilled > 0,
        "expected showcase board to refill stale copper"
    );
    h.files.fills_stored(&h.engine, before);
    h.frame(vec![]);

    assert!(
        !h.files.dirty(),
        "freshly opened unedited 2-board project must NOT show unsaved dot"
    );
    assert!(
        !h.workspace
            .as_ref()
            .is_some_and(|ws| ws.is_any_dirty(&h.engine)),
        "workspace must report clean after fill refill"
    );

    // Leaving via Ctrl+O (`Action::OpenPath` to the same file) must NOT prompt "Save changes?".
    h.files.request(Action::OpenPath(path));
    h.frame(vec![]);
    assert!(
        !h.files.has_blocking_prompt(),
        "opening another project from a clean 2-board file must NOT prompt to save"
    );
    Ok(())
}

/// Regression for experience.md P2:
/// Quitting a clean board while an independent background export job is running
/// must prompt before stopping it, allow keeping waiting, and stop+close only on confirmation.
#[test]
fn quit_on_clean_board_during_active_export_prompts_before_stopping() -> Fallible {
    let mut h = Harness::new()?;
    assert!(!h.files.dirty());

    let out_png = h.dir.path().join("render.png");
    let _hold = h
        .files
        .studio_render_export
        .stage_test_running(Arc::clone(&h.engine.document().project), out_png);
    assert!(h.files.export_running());

    // Request Quit on a clean board while export is running -> prompts instead of immediately closing!
    h.files.request(Action::Close);
    let painted = h.shown();
    assert!(!h.closed(), "must not close immediately while export runs");
    assert_eq!(h.files.quitting(), crate::system_quit::Quitting::Asking);
    assert!(
        painted
            .iter()
            .any(|(t, _)| t == "Export in progress — quit anyway?"),
        "expected export-in-progress quit prompt, got {painted:?}"
    );

    // Clicking "Keep waiting" dismisses the prompt and keeps the export alive!
    h.click("Keep waiting")?;
    assert!(!h.closed());
    assert!(h.files.export_running());
    assert_eq!(h.files.quitting(), crate::system_quit::Quitting::No);

    // Request Quit again and confirm "Stop export and quit" -> stops export and closes cleanly!
    h.files.request(Action::Close);
    h.click("Stop export and quit")?;
    h.until("close after stopping export", Harness::closed)?;
    h.until("export stopped", |h| !h.files.export_running())?;
    Ok(())
}

/// Regression for macOS `smoke.sh` startup open race:
/// When `sparksmith-desktop FILE.sparksmith` starts on a fast GPU (e.g. Apple Silicon Metal),
/// Frame 1 runs `observe_workspace` BEFORE the background `Job::Read` finishes. Because
/// `ProjectWorkspace` and `Controller` both initialize `generation = 0`, Frame 1 must NOT
/// mutate `controller.current.workspace_generation` or cancel the in-flight startup `Open`.
#[test]
fn startup_cli_open_survives_first_frame_observe_workspace() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.sparksmith");
    let example_engine = Engine::demo()?;
    sparksmith_io::write_project(&path, &example_engine.to_file())?;
    let (multi, identity) = sparksmith_io::open_multi_board_project(&path)?;

    let ctx = egui::Context::default();
    let engine = Engine::demo()?;
    let mut files = FileUi::with_directory(
        &ctx,
        rfd::AsyncFileDialog::new(),
        &engine,
        dir.path().join("recovery"),
    );
    // Step 1 (App::new): request open BEFORE Frame 1 while ProjectWorkspace is constructed.
    let ticket = files
        .begin(Kind::Open, None)
        .ok_or("expected startup open ticket")?;
    let mut ws = crate::app::workspace::ProjectWorkspace::single_from_engine(&engine);

    // Step 2 (Fast Frame 1): observe_workspace runs BEFORE Event::Read arrives from worker.
    ws.observe_active(&engine);
    files.observe_workspace(&engine, &ws, 0.016);
    assert!(!files.dirty(), "fresh startup workspace must remain clean");

    // Step 3 (Frame 2): Event::Read arrives -> MUST be accepted and emit Effect::Replace!
    files.receive(Event::Read(
        ticket,
        path.clone(),
        false,
        Ok((Box::new(multi), identity)),
    ));
    let effects = files.tick(&ctx);
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::Replace { path: Some(p), .. } if p == &path
        )),
        "startup CLI open must survive Frame 1 observe_workspace; status={:?}",
        files.status
    );
    Ok(())
}

/// Regression for Save -> Continue Open race:
/// Answering "Save" to "Save changes before continuing?" queues `Effect::Saved` and starts
/// the continuation `Open` ticket in the same `Event::Written` turn. `mark_all_saved` and
/// `adopt_first_save` must NOT bump `workspace.generation` and cancel the in-flight open.
#[test]
fn save_then_continue_open_survives_mark_all_saved() -> Fallible {
    let dir = tempfile::tempdir()?;
    let path_a = dir.path().join("proj-a.sparksmith");
    let path_b = dir.path().join("proj-b.sparksmith");
    write_two_board_project(&path_a, "ProjA", "MainA", "SensorA", false)?;
    write_two_board_project(&path_b, "ProjB", "MainB", "SensorB", false)?;

    let mut h = Harness::in_dir(dir)?;
    open_multi_project_in_harness(&mut h, &path_a)?;
    h.edit("ProjA Edited")?;
    assert!(h.files.dirty());

    // Request opening Project B -> prompts "Save changes before continuing?".
    h.files.request(Action::OpenPath(path_b.clone()));
    h.frame(vec![]);
    assert!(h.files.has_blocking_prompt());

    // Click "Save": completes Save (runs mark_all_saved) and immediately continues Open(path_b).
    h.click("Save")?;
    h.until("save A and open B", |h| {
        h.effects.iter().any(|e| {
            matches!(
                e,
                Effect::ReplaceMultiBoard { path: Some(p), .. } if p == &path_b
            )
        })
    })?;
    assert!(
        !h.files
            .status
            .as_ref()
            .is_some_and(|(_, msg)| msg.contains("Open cancelled")),
        "continuation open must not be cancelled after mark_all_saved; status={:?}",
        h.files.status
    );
    Ok(())
}
