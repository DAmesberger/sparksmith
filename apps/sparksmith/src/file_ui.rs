//! Desktop file workflow. Native picker parenting/filtering follows Solidcraft
//! apps/solidcraft/src/main.rs::services; unsaved choices follow documents.rs.
//! Dialogs stay in the app. Reads, writes, native export and recovery run outside
//! the UI thread; every result retains its document epoch and captured content.
use crate::kit::severity::Level;
use sparksmith_automation::{FileChange, HostFile};
use sparksmith_core::library::standards::Context;
use sparksmith_core::{
    Document, Engine, FirstSave, Project,
    format::{EditorFile, MultiBoardFile},
};
use sparksmith_io::recovery::{
    self, MultiBoardRecoveryRecord, RecoveryEntry, RecoveryStore, Snapshot,
};
use sparksmith_io::{DiskIdentity, SavedDocument, UnsavedCopy, WriteProtected};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError,
        mpsc::{self, Receiver, Sender},
    },
    time::Duration,
};

type Outcome<T> = Result<T, String>;

/// Seconds without an edit before a recovery snapshot is taken.
const SNAPSHOT_IDLE: f64 = 2.0;
/// Seconds of continuous editing after which a snapshot is taken anyway:
/// every edit restarts the idle wait, so without this bound steady work
/// would never be kept (review: crash recovery cadence).
pub(crate) const MAX_SNAPSHOT_INTERVAL: f64 = 30.0;

const SAVE_AS: &str = "Save As…";

/// What Replace does with a write-protected file.
const REPLACE_PROTECTED: &str =
    "Replace puts this version in its place. The file stays write-protected.";

/// Seconds a save may take before the app bar says that the
/// system has not answered.
const HELD_ACCESS: f64 = 3.0;

/// `work` ("Saving…") after `elapsed` seconds on `path`, and when the text
/// next changes: past [`HELD_ACCESS`] it names the file the system has not
/// finished with. Why is not known (a slow disk or network, and on macOS a
/// permission prompt); a file another program holds is never waited for.
fn activity_text(work: &str, path: &Path, elapsed: f64) -> (String, Option<Duration>) {
    if elapsed < HELD_ACCESS {
        let wake = Duration::try_from_secs_f64(HELD_ACCESS - elapsed.max(0.0)).ok();
        return (work.to_owned(), wake);
    }
    let file = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "the file".to_owned());
    let mut text = format!("{work} the system has not finished with {file} yet");
    if cfg!(target_os = "macos") {
        text.push_str("; it may be asking for your permission");
    }
    (text, None)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    epoch: u64,
    workspace_generation: u64,
    revision: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Ticket {
    id: u64,
    stamp: Stamp,
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Transition {
    New,
    Open(Option<PathBuf>),
    /// Open an existing file as an untitled copy (`path: None`), so saving
    /// prompts Save As and never overwrites the source (e.g. bundled examples).
    OpenCopy(PathBuf),
    Close,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Save,
    SaveAsFolder,
    ShareZip,
    Open,
    Export,
    /// Export a high-resolution progressive Halton Studio Render PNG.
    StudioRender,
    /// Print every schematic sheet to a PDF.
    SchematicPdf,
    Restore,
    Close,
}
#[derive(Clone)]
struct Flight {
    ticket: Ticket,
    kind: Kind,
    continuation: Option<Transition>,
}

/// Pure lifecycle state: a successful write can save its captured version
/// without marking later edits saved or carrying on with a destructive action.
struct Controller {
    current: Stamp,
    saved: Option<Stamp>,
    path: Option<PathBuf>,
    /// What `path` held when it was opened or last saved here: a save
    /// replaces it only while it still does (review finding 9).
    disk: Option<DiskIdentity>,
    /// The copy a refused save of this document left.
    unsaved: Option<UnsavedCopy>,
    serial: u64,
    flight: Option<Flight>,
    prompt: Option<Transition>,
    recovery_flight: Option<Ticket>,
    recovered: Option<Stamp>,
}
impl Controller {
    fn new(revision: u64) -> Self {
        let current = Stamp {
            epoch: 0,
            workspace_generation: 0,
            revision,
        };
        Self {
            saved: Some(current.clone()),
            current,
            path: None,
            disk: None,
            unsaved: None,
            serial: 0,
            flight: None,
            prompt: None,
            recovery_flight: None,
            recovered: None,
        }
    }
    fn dirty(&self) -> bool {
        self.saved.as_ref() != Some(&self.current)
    }
    /// The engine revision this document's file (or new project) holds,
    /// if any.
    fn saved_revision(&self) -> Option<u64> {
        self.saved
            .as_ref()
            .filter(|saved| saved.epoch == self.current.epoch)
            .map(|saved| saved.revision)
    }
    /// The current revision holds the saved content again (an undo or redo
    /// back to it): nothing is unsaved.
    fn back_at_saved(&mut self) {
        self.saved = Some(self.current.clone());
    }
    fn observe(&mut self, revision: u64) -> bool {
        let next = Stamp {
            epoch: self.current.epoch,
            workspace_generation: self.current.workspace_generation,
            revision,
        };
        let changed = next != self.current;
        self.current = next;
        changed
    }
    fn allocate(&mut self) -> Outcome<Ticket> {
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or("File request identity exhausted")?;
        Ok(Ticket {
            id: self.serial,
            stamp: self.current.clone(),
        })
    }
    fn start(&mut self, kind: Kind, continuation: Option<Transition>) -> Outcome<Ticket> {
        if self.flight.is_some() {
            return Err("Another file operation is still running".into());
        }
        let ticket = self.allocate()?;
        self.flight = Some(Flight {
            ticket: ticket.clone(),
            kind,
            continuation,
        });
        Ok(ticket)
    }
    fn request(&mut self, transition: Transition) -> Option<Transition> {
        if self.flight.is_some() || self.prompt.is_some() {
            return None;
        }
        if self.dirty() {
            self.prompt = Some(transition);
            None
        } else {
            Some(transition)
        }
    }
    fn take_flight(&mut self, ticket: &Ticket, kind: Kind) -> Option<Flight> {
        if self
            .flight
            .as_ref()
            .is_some_and(|f| f.ticket == *ticket && f.kind == kind)
        {
            self.flight.take()
        } else {
            None
        }
    }
    fn cancel(&mut self, ticket: &Ticket, kind: Kind) {
        if let Some(flight) = self.take_flight(ticket, kind) {
            self.prompt = flight.continuation;
        }
    }
    fn saved(
        &mut self,
        ticket: &Ticket,
        path: PathBuf,
        identity: DiskIdentity,
    ) -> Option<(bool, Option<Transition>)> {
        self.saved_as(ticket, Kind::Save, path, identity)
    }
    fn saved_as(
        &mut self,
        ticket: &Ticket,
        kind: Kind,
        path: PathBuf,
        identity: DiskIdentity,
    ) -> Option<(bool, Option<Transition>)> {
        let flight = self.take_flight(ticket, kind)?;
        if ticket.stamp.epoch != self.current.epoch {
            return None;
        }
        self.path = Some(path);
        self.disk = Some(identity);
        self.unsaved = None;
        self.saved = Some(ticket.stamp.clone());
        let current = ticket.stamp == self.current;
        if !current {
            self.prompt = flight.continuation;
            return Some((false, None));
        }
        Some((true, flight.continuation))
    }
    fn accept(&mut self, ticket: &Ticket, kind: Kind) -> bool {
        self.take_flight(ticket, kind).is_some() && ticket.stamp == self.current
    }
    fn adopt(
        &mut self,
        revision: u64,
        path: Option<PathBuf>,
        identity: Option<DiskIdentity>,
        recovered: bool,
    ) -> Outcome<()> {
        let epoch = self
            .current
            .epoch
            .checked_add(1)
            .ok_or("Document identity exhausted")?;
        self.current = Stamp {
            epoch,
            workspace_generation: 0,
            revision,
        };
        self.saved = if recovered {
            None
        } else {
            Some(self.current.clone())
        };
        self.disk = identity.filter(|_| path.is_some());
        self.unsaved = None;
        self.path = path;
        self.flight = None;
        self.prompt = None;
        self.recovered = None;
        Ok(())
    }
    fn finish_recovery(&mut self, ticket: &Ticket, success: bool, removed: bool) {
        if self.recovery_flight.as_ref() != Some(ticket) {
            return;
        }
        self.recovery_flight = None;
        if success && ticket.stamp == self.current {
            self.recovered = if removed {
                None
            } else {
                Some(ticket.stamp.clone())
            };
        }
    }
}

pub enum Action {
    New,
    Open,
    OpenPath(PathBuf),
    /// Open `PathBuf` as an untitled copy (saving prompts Save As).
    OpenCopy(PathBuf),
    Save,
    SaveAs,
    SaveAsFolder,
    ShareZip,
    Export,
    ExportSchematicPdf,
    Close,
}

/// Immediate scheduling result of [`FileUi::request_open_path`] (F3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenPathRequest {
    /// Background file read started immediately at document `epoch`.
    Started { epoch: u64 },
    /// Paused behind the unsaved-changes confirmation prompt at document `epoch`.
    Prompting { epoch: u64 },
    /// Refused because another file operation or modal prompt is already active.
    Busy,
}

/// Terminal non-load outcome of a tracked `OpenPath` transition (F3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenPathOutcome {
    /// The requested path failed to read or resolve.
    Failed { path: PathBuf, error: String },
    /// The user canceled the unsaved-changes prompt or the document changed
    /// before the read completed.
    Canceled { path: PathBuf },
}
pub enum Effect {
    Replace {
        document: Box<EditorFile>,
        path: Option<PathBuf>,
        /// What the opened file held, for its next save.
        identity: Option<DiskIdentity>,
        recovered: bool,
        /// A recovery's saved file: the recovered document is one undo
        /// step over it.
        saved: Option<Box<EditorFile>>,
        /// A new project made for a run ([`FileUi::ask_new_for_run`]): the
        /// run carries on in it.
        for_run: bool,
    },
    /// A save gave the project its name or identity
    /// (`sparksmith_core::first_save`): the engine takes them
    /// (`Engine::adopt_first_save`), then call [`FileUi::first_saved`].
    /// `saved` says the write saved the current revision.
    FirstSave {
        given: FirstSave,
        saved: bool,
    },
    /// Open or recover a multi-board or non-default-board container into the
    /// Desktop [`crate::app::workspace::ProjectWorkspace`].
    ReplaceMultiBoard {
        multi: Box<MultiBoardFile>,
        active_board_id: Option<String>,
        path: Option<PathBuf>,
        identity: Option<DiskIdentity>,
        recovered: bool,
        for_run: bool,
    },
    /// The current workspace snapshot finished saving cleanly.
    Saved,
    Close,
}

enum Job {
    /// Read a project file; when the `bool` is true, open as an untitled copy.
    Read(Ticket, PathBuf, bool),
    /// Write the document (or full multi-board container); replace the file
    /// only while it holds the identity, when one is given.
    Write(
        Ticket,
        PathBuf,
        Document,
        Option<(MultiBoardFile, String)>,
        Option<DiskIdentity>,
        Option<UnsavedCopy>,
        WriteProtected,
    ),
    WriteFolder(Ticket, PathBuf, Document, Option<(MultiBoardFile, String)>),
    ShareZip(Ticket, PathBuf, Document, Option<(MultiBoardFile, String)>),
    SchematicPdf(Ticket, PathBuf, Arc<Project>, WriteProtected),
    Recover(
        Ticket,
        Document,
        Option<(MultiBoardFile, String)>,
        Option<PathBuf>,
    ),
    ClearRecovery(Ticket, bool),
    Restore(Ticket, Snapshot),
    DiscardRecovery(Snapshot),
    /// Discard the older sessions the listing named but did not read.
    DiscardOlder(Vec<Snapshot>),
}
enum Event {
    Startup(Outcome<recovery::Listing>),
    Picked(Ticket, Kind, Option<PathBuf>),
    PickerUnavailable(Ticket, Kind),
    Read(
        Ticket,
        PathBuf,
        bool,
        Outcome<(Box<MultiBoardFile>, DiskIdentity)>,
    ),
    Written(Ticket, PathBuf, Outcome<Wrote>),
    FolderWritten(Ticket, PathBuf, Outcome<Box<SavedDocument>>),
    ZipShared(Ticket, PathBuf, Outcome<()>),
    PdfExported(Ticket, PathBuf, Arc<Project>, Outcome<Printed>),
    Recovered(Ticket, bool, bool, Outcome<()>),
    /// The multi-board recovery record, its snapshot, and (for default
    /// single-board files) the file it was saved from so recovery is one undo
    /// step over it.
    Restored(
        Ticket,
        Outcome<Box<(MultiBoardRecoveryRecord, Snapshot, Option<EditorFile>)>>,
    ),
    Discarded(Snapshot, Outcome<()>),
    /// The older sessions that are gone, and why the rest are not.
    DiscardedOlder(Vec<PathBuf>, Outcome<()>),
}

/// What a save wrote.
enum Wrote {
    /// The file it was for, and what it holds now.
    Saved(Box<SavedDocument>),
    /// The file changed on disk since it was opened: it is kept, and this
    /// document went to a new file beside it.
    Kept(Box<sparksmith_io::Conflict>),
    /// Nothing: another program has the file open.
    InUse(Box<sparksmith_io::InUse>),
    /// Nothing: the file is write-protected; what to say.
    Protected(String),
}

/// What a PDF export wrote.
enum Printed {
    Pages(usize),
    /// Nothing: the file is write-protected; what to say.
    Protected(String),
}

/// A refused save, or PDF export, to answer.
#[derive(Clone)]
struct NotSaved {
    path: PathBuf,
    said: String,
    /// The file is write-protected, which the person may replace; else
    /// another program has it, and the save can be tried again.
    protected: bool,
    /// The document of a refused PDF export.
    pdf: Option<Arc<Project>>,
}

/// This session's recovery snapshot, which the file worker writes while the
/// app runs and the app itself when it ends: then behind no other file job.
struct Recovery {
    /// Where, or why nowhere.
    directory: Outcome<PathBuf>,
    store: Mutex<Store>,
    /// The standards documents are written with, as the worker's.
    context: Option<Arc<Context>>,
}

enum Store {
    /// Not made yet.
    New,
    Ready(RecoveryStore),
    /// There is none, and why.
    Off(String),
    /// The app has ended: nothing changes its last snapshot.
    Ended,
}

impl Recovery {
    fn new(directory: Outcome<PathBuf>) -> Self {
        Self {
            directory,
            store: Mutex::new(Store::New),
            context: Context::current().ok(),
        }
    }

    /// The store, made when it was not yet. Never held across anything but
    /// recovery's own writes.
    fn lock(&self) -> MutexGuard<'_, Store> {
        self.made(self.store.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn made<'a>(&self, mut store: MutexGuard<'a, Store>) -> MutexGuard<'a, Store> {
        if matches!(*store, Store::New) {
            let made = self.directory.as_ref().map_err(Clone::clone).and_then(|d| {
                RecoveryStore::new(d)
                    .map_err(|e| format!("Recovery unavailable: cannot use {}: {e}", d.display()))
            });
            *store = match made {
                Ok(made) => Store::Ready(made),
                Err(why) => Store::Off(why),
            };
        }
        store
    }

    /// The last snapshot: `document`, and after it none is written or
    /// removed by a job still waiting. One being written is waited for,
    /// however long it takes; `say` is told so.
    fn end_with(
        &self,
        document: &Document,
        multi: Option<&(MultiBoardFile, String)>,
        origin: Option<&Path>,
        say: &mut dyn FnMut(&str),
    ) -> Outcome<()> {
        let mut store = match self.store.try_lock() {
            Ok(store) => self.made(store),
            Err(TryLockError::Poisoned(store)) => self.made(store.into_inner()),
            Err(TryLockError::WouldBlock) => {
                say("Waiting for the recovery copy being written");
                self.lock()
            }
        };
        let _context = self.context.as_ref().map(|c| c.enter());
        let written = match multi {
            Some((multi, active_id)) => store.write_multi(multi, active_id, origin),
            None => store.write(document, origin),
        };
        if written.is_ok() {
            *store = Store::Ended;
        }
        written
    }
}

impl Store {
    fn write(&mut self, document: &Document, origin: Option<&Path>) -> Outcome<()> {
        match self {
            Self::Ready(store) => store
                .write(&EditorFile::from_document(document), origin)
                .map_err(|e| e.to_string()),
            Self::Off(why) => Err(why.clone()),
            Self::New | Self::Ended => Err("The app is ending".into()),
        }
    }

    fn write_multi(
        &mut self,
        multi: &MultiBoardFile,
        active_board_id: &str,
        origin: Option<&Path>,
    ) -> Outcome<()> {
        match self {
            Self::Ready(store) => store
                .write_multi_board(multi, active_board_id, origin)
                .map_err(|e| e.to_string()),
            Self::Off(why) => Err(why.clone()),
            Self::New | Self::Ended => Err("The app is ending".into()),
        }
    }

    fn remove_own(&mut self) -> Outcome<()> {
        match self {
            Self::Ready(store) => store.remove_own().map_err(|e| e.to_string()),
            Self::New | Self::Off(_) | Self::Ended => Ok(()),
        }
    }
}

/// The file worker. Without a recovery folder files still open and save,
/// and startup reports that recovery is off.
fn worker(ctx: egui::Context, recovery: Arc<Recovery>, events: Sender<Event>) -> Sender<Job> {
    let (sender, jobs) = mpsc::channel();
    std::thread::spawn(sparksmith_core::library::standards::carried(move || {
        let directory = &recovery.directory;
        let off = match &*recovery.lock() {
            Store::Off(why) => Some(why.clone()),
            _ => None,
        };
        let startup = match (directory, off) {
            (Err(error), _) => Err(format!(
                "Recovery unavailable: {error}. Unsaved work is not kept if {product} stops.",
                product = sparksmith_core::product::NAME
            )),
            (_, Some(error)) => Err(format!(
                "{error}. Unsaved work is not kept if {product} stops.",
                product = sparksmith_core::product::NAME
            )),
            (Ok(directory), None) => recovery::list(directory).map_err(|e| e.to_string()),
        };
        if events.send(Event::Startup(startup)).is_err() {
            return;
        }
        ctx.request_repaint();
        while let Ok(job) = jobs.recv() {
            let result = match job {
                Job::Read(ticket, path, as_copy) => {
                    let value = sparksmith_io::open_multi_board_project(&path)
                        .map(|(multi, id)| (Box::new(multi), id))
                        .map_err(|e| e.to_string());
                    Event::Read(ticket, path, as_copy, value)
                }

                Job::Write(ticket, path, document, multi, expected, unsaved, protected) => {
                    // A random nonce: two new projects saved under one file
                    // name are still two projects.
                    let nonce = sparksmith_io::interface::random_hex().unwrap_or_default();
                    // The deep copy into the file form happens here, off the UI thread.
                    let result = if let Some((multi, active_id)) = multi {
                        match sparksmith_io::save_multi_board_document(
                            &path,
                            &multi,
                            &active_id,
                            expected,
                            &nonce,
                            unsaved.as_ref(),
                            protected,
                        ) {
                            Ok(saved) => {
                                let active_doc = saved
                                    .multi
                                    .board(&active_id)
                                    .cloned()
                                    .map(EditorFile::into_document)
                                    .unwrap_or(document);
                                Ok(Wrote::Saved(Box::new(SavedDocument {
                                    identity: saved.identity,
                                    document: active_doc,
                                    first: saved.first,
                                })))
                            }
                            Err(sparksmith_io::Error::Conflict(conflict)) => {
                                Ok(Wrote::Kept(conflict))
                            }
                            Err(sparksmith_io::Error::InUse(in_use)) => Ok(Wrote::InUse(in_use)),
                            Err(error @ sparksmith_io::Error::WriteProtected(_)) => {
                                Ok(Wrote::Protected(error.to_string()))
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    } else {
                        match sparksmith_io::save_document(
                            &path,
                            &document,
                            expected,
                            &nonce,
                            unsaved.as_ref(),
                            protected,
                        ) {
                            Ok(saved) => Ok(Wrote::Saved(Box::new(saved))),
                            Err(sparksmith_io::Error::Conflict(conflict)) => {
                                Ok(Wrote::Kept(conflict))
                            }
                            Err(sparksmith_io::Error::InUse(in_use)) => Ok(Wrote::InUse(in_use)),
                            Err(error @ sparksmith_io::Error::WriteProtected(_)) => {
                                Ok(Wrote::Protected(error.to_string()))
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    };
                    Event::Written(ticket, path, result)
                }
                Job::WriteFolder(ticket, path, document, multi) => {
                    let nonce = sparksmith_io::interface::random_hex().unwrap_or_default();
                    let result = if path.exists() && !path.is_dir() {
                        Err(
                            "Choose a new .sparksmith folder path (a file already exists there)"
                                .into(),
                        )
                    } else if let Some((mut multi, active_id)) = multi {
                        let mut written_doc = document;
                        let first = sparksmith_core::first_save(&mut written_doc, &path, &nonce);
                        if !first.is_empty() {
                            let was_single_default_name = multi.board_entries.len() == 1
                                && multi.board_entries[0].id
                                    == sparksmith_core::format::DEFAULT_BOARD_ID
                                && multi.board_entries[0].name == multi.name;
                            multi.name = written_doc.project.name.clone();
                            multi.project_id = written_doc.project.production.project_id.clone();
                            if was_single_default_name {
                                multi.board_entries[0].name = multi.name.clone();
                            }
                            for board in multi.boards.values_mut() {
                                board.project.name = multi.name.clone();
                                board.project.production.project_id = multi.project_id.clone();
                            }
                        } else if let Some(pid) = written_doc.project.production.project_id.as_ref()
                        {
                            if multi.project_id.is_none() {
                                multi.project_id = Some(pid.clone());
                            }
                            for board in multi.boards.values_mut() {
                                if board.project.production.project_id.is_none() {
                                    board.project.production.project_id = Some(pid.clone());
                                }
                            }
                        }
                        let _ = active_id;
                        sparksmith_io::write_multi_board_project_folder(&path, &multi)
                            .map(|identity| {
                                Box::new(SavedDocument {
                                    identity,
                                    document: written_doc,
                                    first,
                                })
                            })
                            .map_err(|e| e.to_string())
                    } else {
                        let mut written = document;
                        let first = sparksmith_core::first_save(&mut written, &path, &nonce);
                        sparksmith_io::write_project_folder(
                            &path,
                            &EditorFile::from_document(&written),
                        )
                        .map(|identity| {
                            Box::new(SavedDocument {
                                identity,
                                document: written,
                                first,
                            })
                        })
                        .map_err(|e| e.to_string())
                    };
                    Event::FolderWritten(ticket, path, result)
                }
                Job::ShareZip(ticket, path, document, multi) => {
                    let result = if path.is_dir() {
                        Err("Choose a .sparksmith file path (cannot overwrite a folder with a single file)".into())
                    } else if let Some((multi, _)) = multi {
                        sparksmith_io::write_multi_board_project(&path, &multi)
                            .map_err(|e| e.to_string())
                    } else {
                        sparksmith_io::write_project(&path, &EditorFile::from_document(&document))
                            .map_err(|e| e.to_string())
                    };
                    Event::ZipShared(ticket, path, result)
                }
                Job::SchematicPdf(ticket, path, project, protected) => {
                    let result = match sparksmith_io::schematic_pdf::export_schematic_pdf(
                        &project,
                        &[],
                        &path,
                        protected,
                    ) {
                        Ok(pages) => Ok(Printed::Pages(pages)),
                        Err(error @ sparksmith_io::Error::WriteProtected(_)) => {
                            Ok(Printed::Protected(error.to_string()))
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    Event::PdfExported(ticket, path, project, result)
                }
                Job::Recover(ticket, document, multi, origin) => {
                    let result = match multi {
                        Some((multi, active_id)) => {
                            recovery
                                .lock()
                                .write_multi(&multi, &active_id, origin.as_deref())
                        }
                        None => recovery.lock().write(&document, origin.as_deref()),
                    };
                    Event::Recovered(ticket, false, false, result)
                }
                Job::ClearRecovery(ticket, close) => {
                    let result = recovery.lock().remove_own();
                    Event::Recovered(ticket, true, close, result)
                }
                Job::Restore(ticket, snapshot) => {
                    let result = directory.as_ref().map_err(Clone::clone).and_then(|dir| {
                        recovery::restore_multi_board(dir, &snapshot)
                            .map(|(record, snapshot)| {
                                let saved = if record.multi.is_default_single_board() {
                                    record
                                        .original_path
                                        .as_deref()
                                        .and_then(|p| sparksmith_io::read_project(p).ok())
                                } else {
                                    None
                                };
                                Box::new((record, snapshot, saved))
                            })
                            .map_err(|e| e.to_string())
                    });
                    Event::Restored(ticket, result)
                }
                Job::DiscardRecovery(path) => {
                    let result = directory
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|d| recovery::remove_entry(d, &path).map_err(|e| e.to_string()));
                    Event::Discarded(path, result)
                }
                Job::DiscardOlder(paths) => {
                    let mut removed = Vec::new();
                    let mut result = Ok(());
                    for path in paths {
                        match directory.as_ref().map_err(Clone::clone).and_then(|d| {
                            recovery::remove_entry(d, &path).map_err(|e| e.to_string())
                        }) {
                            Ok(()) => removed.push(path.path().to_path_buf()),
                            Err(error) => {
                                result = Err(error);
                                break;
                            }
                        }
                    }
                    Event::DiscardedOlder(removed, result)
                }
            };
            if events.send(result).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    }));
    sender
}

pub struct FileUi {
    controller: Controller,
    /// The current document; cloning shares its data.
    document: Document,
    captured: Option<Document>,
    /// Multi-board snapshot cached for multi-board / non-default saves & recovery,
    /// bound strictly to `(document_epoch, workspace_generation, active_revision)`.
    multi_snapshot: Option<(MultiBoardFile, String)>,
    captured_multi: Option<(MultiBoardFile, String)>,
    multi_snapshot_key: Option<(u64, u64, u64)>,
    workspace_dirty: bool,
    /// Quitting a clean document while a 3D model or studio render export is running.
    quit_export_prompt: bool,
    /// The content last saved (or opened). Undo and redo restore shared
    /// snapshots, so returning to it is seen by identity, not by revision.
    saved_document: Option<Document>,
    picker: rfd::AsyncFileDialog,
    folder: PathBuf,
    sender: Sender<Job>,
    /// The session's recovery snapshot.
    recovery: Arc<Recovery>,
    event_sender: Sender<Event>,
    receiver: Receiver<Event>,
    effects: Vec<Effect>,
    /// The latest file message and how it reads.
    status: Option<(Level, String)>,
    recoveries: Vec<RecoveryEntry>,
    /// Older session files past the listing's read limit, named so the
    /// recovery question can say so and offer to discard them.
    older_recoveries: Vec<Snapshot>,
    /// The recovery the dialog would restore or discard.
    recovery_selected: usize,
    /// Two-step inline confirmation pending for discarding the selected recovery.
    confirm_discard_recovery: bool,
    /// Two-step inline confirmation pending for discarding older unlisted recoveries.
    confirm_discard_older: bool,
    /// A restored session file, removed once this session has saved its
    /// own recovery snapshot of the restored document (so the work is never
    /// in no file at all).
    restored_source: Option<(u64, Snapshot)>,
    /// The file a restored session was opened from: until the project has
    /// a path, the save panel proposes its name and folder.
    restored_origin: Option<PathBuf>,
    recovery_choice_pending: bool,
    changed_at: f64,
    /// When the first edit no snapshot was started for happened.
    unkept_since: Option<f64>,
    recovery_retry_at: f64,
    now: f64,
    /// Quitting was asked for while a file operation ran: ask once it ends.
    close_pending: bool,
    /// The save request whose file is being written (not while its save
    /// panel is open), for [`FileUi::saving`].
    writing: Option<u64>,
    /// When the running save sent its file to the worker, and
    /// the file, for [`FileUi::activity`].
    access: (f64, PathBuf),
    /// The window is closing with the user's answer (or nothing unsaved):
    /// the exit keeps no recovery copy.
    closed: bool,
    /// A refused save to answer.
    not_saved: Option<NotSaved>,
    /// Export to SolidCraft: its window and the export running on its own
    /// thread, which saving and recovery do not wait for.
    model_export: crate::model_export::ModelExport,
    studio_render_export: crate::studio_render_export::StudioRenderExport,
    /// A New asked for a run (an import that makes a new project): the
    /// unsaved-changes question is open for it, then how it ended.
    run_new: RunNew,
    /// A Save As asked for the assistant on an untitled project: the native
    /// save dialog is open for it, then the saved path or refusal.
    run_save: RunSave,
    /// Last path whose save finished, consumed by the async thumbnail worker
    /// strictly off the save critical path.
    saved_thumbnail_path: Option<PathBuf>,
    /// Monotonic counter incremented whenever a file is opened or saved to disk,
    /// allowing sync status to re-hash the local file once per save/open (F8).
    save_generation: u64,
    /// Most recent canceled/failed `OpenPath` outcome for deep-link tracking (F3).
    last_open_outcome: Option<OpenPathOutcome>,
}

/// Summary of one pending crash-recovery session for the Home screen's RECENT list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoverySummary {
    pub index: usize,
    pub project_name: String,
    pub age: String,
    pub saved_timestamp: String,
    pub instances: usize,
    pub original_path: Option<PathBuf>,
    pub error: Option<String>,
}
/// A New asked for a run, through the person's own unsaved-changes
/// question ([`FileUi::ask_new_for_run`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum RunNew {
    #[default]
    None,
    Asking,
    /// The new project was made (`Ok`), or the person kept theirs open.
    Ended(Result<(), String>),
}
/// A Save As asked for the assistant on an untitled project
/// ([`FileUi::ask_save_for_run`]).
#[derive(Clone, Debug, Default, PartialEq)]
enum RunSave {
    #[default]
    None,
    Asking,
    Ended(Result<PathBuf, String>),
}
impl FileUi {
    pub fn new(cc: &eframe::CreationContext<'_>, engine: &Engine) -> Self {
        let picker = rfd::AsyncFileDialog::new().set_parent(cc);
        let directory =
            sparksmith_io::settings::UserDirs::recovery_from_env().map_err(|e| e.to_string());
        Self::with_recovery(&cc.egui_ctx, picker, engine, directory)
    }
    /// The file workflow with recovery snapshots in `directory` (tests).
    #[cfg(test)]
    pub(crate) fn with_directory(
        ctx: &egui::Context,
        picker: rfd::AsyncFileDialog,
        engine: &Engine,
        directory: PathBuf,
    ) -> Self {
        Self::with_recovery(ctx, picker, engine, Ok(directory))
    }
    /// The file workflow with recovery snapshots in `directory`, or none,
    /// said at startup, when there is no recovery folder.
    fn with_recovery(
        ctx: &egui::Context,
        picker: rfd::AsyncFileDialog,
        engine: &Engine,
        directory: Outcome<PathBuf>,
    ) -> Self {
        let (events, receiver) = mpsc::channel();
        let recovery = Arc::new(Recovery::new(directory));
        let sender = worker(ctx.clone(), Arc::clone(&recovery), events.clone());
        Self {
            controller: Controller::new(engine.revision()),
            document: engine.document().clone(),
            captured: None,
            multi_snapshot: None,
            captured_multi: None,
            multi_snapshot_key: None,
            workspace_dirty: false,
            quit_export_prompt: false,
            saved_document: Some(engine.document().clone()),
            picker,
            folder: home_directory(),
            sender,
            recovery,
            event_sender: events,
            receiver,
            effects: vec![],
            status: None,
            recoveries: vec![],
            older_recoveries: vec![],
            recovery_selected: 0,
            confirm_discard_recovery: false,
            confirm_discard_older: false,
            restored_source: None,
            restored_origin: None,
            recovery_choice_pending: false,
            changed_at: 0.0,
            unkept_since: None,
            recovery_retry_at: 0.0,
            now: 0.0,
            close_pending: false,
            run_new: RunNew::None,
            run_save: RunSave::None,
            saved_thumbnail_path: None,
            save_generation: 0,
            last_open_outcome: None,
            writing: None,

            access: (0.0, PathBuf::new()),
            closed: false,
            not_saved: None,
            model_export: crate::model_export::ModelExport::new(ctx),
            studio_render_export: crate::studio_render_export::StudioRenderExport::new(ctx),
        }
    }
    pub fn observe(&mut self, engine: &Engine, now: f64) {
        self.now = now;
        // A change without a revision (a hosted first save's name and identity) is
        // the engine's document too: the window saves and recovers it.
        if !same_document(&self.document, engine.document()) {
            self.document = engine.document().clone();
        }
        if self.controller.observe(engine.revision()) {
            self.document = engine.document().clone();
            self.changed_at = now;
            self.unkept_since.get_or_insert(now);
            if self.controller.dirty()
                && self.saved_document.as_ref().is_some_and(|saved| {
                    same_content(saved, &self.document) || only_unedited_drafts(saved, engine)
                })
            {
                self.controller.back_at_saved();
                self.clear_recovery(false);
            }
        }
    }
    /// The fill worker stored copper on top of revision `before` (no undo
    /// step). Fill copper is derived and never saved, so when `before` was
    /// the saved content the new revision is too: opening a file and
    /// letting it refill leaves nothing unsaved.
    pub fn fills_stored(&mut self, engine: &Engine, before: u64) {
        let saved = !self.controller.dirty() && self.controller.current.revision == before;
        self.observe(engine, self.now);
        if saved && self.controller.dirty() {
            self.controller.back_at_saved();
            self.saved_document = Some(self.document.clone());
            self.clear_recovery(false);
        }
    }
    /// The engine took what the first save wrote ([`Effect::FirstSave`]):
    /// when that save was current, the engine's document is the saved one.
    pub fn first_saved(&mut self, engine: &Engine, saved: bool) {
        self.observe(engine, self.now);
        self.multi_snapshot = None;
        self.multi_snapshot_key = None;
        if saved {
            self.controller.back_at_saved();
            self.saved_document = Some(self.document.clone());
        }
    }
    /// Observe the active board engine alongside the multi-board
    /// [`crate::app::workspace::ProjectWorkspace`], keeping dirty state and
    /// multi-board save/recovery snapshots synchronized across board switches
    /// and strictly bound to `(document_epoch, workspace_generation, active_revision)`.
    pub(crate) fn observe_workspace(
        &mut self,
        engine: &Engine,
        workspace: &crate::app::workspace::ProjectWorkspace,
        now: f64,
    ) {
        self.observe(engine, now);
        let epoch = self.controller.current.epoch;
        let dirty_now = workspace.is_any_dirty(engine);

        if self.controller.current.workspace_generation != workspace.generation {
            self.controller.current.workspace_generation = workspace.generation;
        }

        let needs_multi = workspace.needs_multi_board_io(engine);
        if needs_multi {
            if dirty_now && !self.controller.dirty() {
                self.controller.saved = None;
                self.changed_at = now;
                self.unkept_since.get_or_insert(now);
            } else if !dirty_now && self.controller.dirty() {
                self.controller.back_at_saved();
                self.clear_recovery(false);
            }
            self.workspace_dirty = dirty_now;
            let snapshot_key = (epoch, workspace.generation, engine.revision());
            if self.multi_snapshot.is_none() || self.multi_snapshot_key != Some(snapshot_key) {
                self.multi_snapshot = Some((
                    workspace.to_multi_board_file(engine),
                    workspace.active_board_id().to_owned(),
                ));
                self.multi_snapshot_key = Some(snapshot_key);
            }
        } else {
            if !dirty_now
                && self.controller.dirty()
                && self.controller.saved.as_ref().is_some_and(|s| {
                    s.epoch == epoch && s.revision == self.controller.current.revision
                })
            {
                self.controller.back_at_saved();
            }
            self.workspace_dirty = false;
            self.multi_snapshot = None;
            self.multi_snapshot_key = None;
        }
    }

    /// Return the cached multi-board snapshot only if it belongs to the active
    /// document epoch (preventing cross-project snapshot reuse).
    fn current_epoch_multi_snapshot(&self) -> Option<(MultiBoardFile, String)> {
        let epoch = self.controller.current.epoch;
        if self.multi_snapshot_key.is_some_and(|(e, _, _)| e == epoch) {
            self.multi_snapshot.clone()
        } else {
            None
        }
    }

    /// Whether an independent export job (3D model or studio render) that
    /// quitting would abort is currently running.
    pub fn export_running(&self) -> bool {
        self.model_export.busy() || self.studio_render_export.busy()
    }

    pub fn dirty(&self) -> bool {
        self.controller.dirty() || self.workspace_dirty
    }
    pub fn path(&self) -> Option<&Path> {
        self.controller.path.as_deref()
    }
    /// Current monotonic document epoch (increments on every adopted open/new).
    pub fn document_epoch(&self) -> u64 {
        self.controller.current.epoch
    }
    /// Monotonic counter incremented whenever the window's file is opened or
    /// saved to disk, so sync badges can refresh the local file hash once per
    /// disk write rather than hashing on every frame (F8).
    pub fn save_generation(&self) -> u64 {
        self.save_generation
    }
    /// Last observed [`DiskIdentity`] of the window's file on disk.
    pub fn disk_identity(&self) -> Option<DiskIdentity> {
        self.controller.disk
    }
    /// Consume the latest canceled/failed `OpenPath` outcome, if any (F3).
    pub fn take_open_outcome(&mut self) -> Option<OpenPathOutcome> {
        self.last_open_outcome.take()
    }
    /// Request opening `path` and report immediately whether the read started,
    /// paused for an unsaved-changes prompt, or was refused as busy (F3).
    pub fn request_open_path(&mut self, path: PathBuf) -> OpenPathRequest {
        if self.busy() || self.prompting() {
            return OpenPathRequest::Busy;
        }
        let epoch = self.controller.current.epoch;
        self.last_open_outcome = None;
        if let Some(transition) = self.controller.request(Transition::Open(Some(path))) {
            self.proceed(transition);
            OpenPathRequest::Started { epoch }
        } else {
            OpenPathRequest::Prompting { epoch }
        }
    }
    /// The file a project without a path of its own was restored from: its
    /// first save proposes, and gives an Untitled
    /// project, this file's name.
    pub fn unsaved_origin(&self) -> Option<&Path> {
        self.restored_origin
            .as_deref()
            .filter(|_| self.controller.path.is_none())
    }
    pub fn busy(&self) -> bool {
        self.controller.flight.is_some() || self.recovery_choice_pending
    }
    /// The recovery question open or answered, as at a start after a crash
    /// (tests).
    #[cfg(test)]
    pub(crate) fn set_recovery_question(&mut self, open: bool) {
        self.recovery_choice_pending = open;
    }
    /// A run asks for a new project while the open one holds unsaved
    /// work: the person's own question (save, don't save or cancel) is
    /// opened, as File › New opens it. `false` when it could not be asked
    /// (a file operation or question is open, or nothing is unsaved).
    pub fn ask_new_for_run(&mut self) -> bool {
        if self.busy() || self.prompting() || self.run_new == RunNew::Asking {
            return false;
        }
        match self.controller.request(Transition::New) {
            None if self.controller.prompt.is_some() => {
                self.run_new = RunNew::Asking;
                true
            }
            _ => false,
        }
    }
    /// Cancel any unsaved-changes prompt opened for a run's `project.new`
    /// (for example when the person presses Stop), so the stale dialog cannot
    /// replace the document after the run stopped.
    pub fn cancel_run_new(&mut self) {
        if self.run_new == RunNew::Asking {
            self.controller.prompt = None;
            self.run_new = RunNew::None;
        } else if matches!(self.run_new, RunNew::Ended(_)) {
            self.run_new = RunNew::None;
        }
    }
    /// How the run's New ended, once: made, or the person kept the open
    /// project (they cancelled the question or the save it led to).
    pub fn take_run_new(&mut self) -> Option<Result<(), String>> {
        if self.run_new == RunNew::Asking && !self.busy() && !self.prompting() {
            self.run_new = RunNew::Ended(Err(KEPT.to_owned()));
        }
        match std::mem::take(&mut self.run_new) {
            RunNew::Ended(ended) => Some(ended),
            other => {
                self.run_new = other;
                None
            }
        }
    }
    /// The assistant asks to save an untitled project: open the native Save As
    /// dialog so the person chooses a file directly instead of typing a raw
    /// path. `false` when another file operation or prompt is already active.
    pub fn ask_save_for_run(&mut self) -> bool {
        if self.busy() || self.prompting() || self.run_save == RunSave::Asking {
            return false;
        }
        self.save(true, None);
        if self.busy() {
            self.run_save = RunSave::Asking;
            true
        } else {
            false
        }
    }
    /// Cancel tracking of an assistant-triggered Save As (e.g. on Stop).
    pub fn cancel_run_save(&mut self) {
        self.run_save = RunSave::None;
    }
    /// How the assistant's Save As ended, once: saved path, or cancelled/failed.
    pub fn take_run_save(&mut self) -> Option<Result<PathBuf, String>> {
        if self.run_save == RunSave::Asking && !self.busy() && !self.prompting() {
            self.run_save = RunSave::Ended(Err("Save cancelled by the person.".to_owned()));
        }
        match std::mem::take(&mut self.run_save) {
            RunSave::Ended(ended) => Some(ended),
            other => {
                self.run_save = other;
                None
            }
        }
    }
    /// A save is writing its file: from the request (or the save panel's
    /// answer) until the write ends, however long the system holds it.
    pub fn saving(&self) -> bool {
        self.controller.flight.as_ref().is_some_and(|f| {
            matches!(f.kind, Kind::Save | Kind::SaveAsFolder) && Some(f.ticket.id) == self.writing
        })
    }
    /// The app bar's text for a running save, and when it next
    /// changes. One the system holds past [`HELD_ACCESS`] (a permission
    /// prompt behind the window, a slow disk) says what it waits for.
    pub fn activity(&self) -> Option<(String, Option<Duration>)> {
        let work = if self.saving() {
            "Saving\u{2026}"
        } else {
            return None;
        };
        let (since, path) = &self.access;
        Some(activity_text(work, path, self.now - since))
    }
    /// Where a quit stands ([`crate::system_quit`]): the window closes,
    /// the quit goes on (its question, the save it led to, or the recovery
    /// copy's removal), or none goes on.
    pub fn quitting(&self) -> crate::system_quit::Quitting {
        use crate::system_quit::Quitting;
        if self.closed {
            return Quitting::Closed;
        }
        let flight = self.controller.flight.as_ref().is_some_and(|f| {
            f.kind == Kind::Close || matches!(f.continuation, Some(Transition::Close))
        });
        if self.close_pending
            || self.quit_export_prompt
            || flight
            || matches!(self.controller.prompt, Some(Transition::Close))
        {
            Quitting::Asking
        } else {
            Quitting::No
        }
    }
    pub fn prompting(&self) -> bool {
        self.controller.prompt.is_some()
            || self.not_saved.is_some()
            || self.quit_export_prompt
            || !self.recoveries.is_empty()
    }
    /// Whether a non-recovery modal prompt (unsaved-changes, quit-export, or save-refused) is active.
    pub fn has_blocking_prompt(&self) -> bool {
        self.controller.prompt.is_some() || self.not_saved.is_some() || self.quit_export_prompt
    }
    /// Take the path of a just-completed save so async thumbnail refresh can
    /// run off the save critical path.
    pub fn take_saved_path(&mut self) -> Option<PathBuf> {
        self.saved_thumbnail_path.take()
    }
    /// Pending startup crash-recovery sessions for inline display on Home.
    pub fn recovery_summaries(&self) -> Vec<RecoverySummary> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        self.recoveries
            .iter()
            .enumerate()
            .map(|(index, entry)| RecoverySummary {
                index,
                project_name: entry.project_name.clone(),
                age: recovery_age(entry.saved_unix_ms, now_ms),
                saved_timestamp: format_utc_timestamp(entry.saved_unix_ms),
                instances: entry.instances,
                original_path: entry.original_path.clone(),
                error: entry.error.clone(),
            })
            .collect()
    }
    /// Number of older crash-recovery sessions beyond the listing limit.
    pub fn older_recovery_count(&self) -> usize {
        self.older_recoveries.len()
    }
    /// Restore a pending recovery session by index (from the Home inline row).
    pub fn restore_recovery(&mut self, index: usize) {
        if self.busy() {
            return;
        }
        let Some(entry) = self.recoveries.get(index).cloned() else {
            return;
        };
        if entry.error.is_some() {
            return;
        }
        if let Some(ticket) = self.begin(Kind::Restore, None) {
            self.recovery_selected = index;
            self.recovery_choice_pending = true;
            self.send(Job::Restore(ticket, entry.snapshot));
        }
    }
    /// Discard a pending recovery session by index (from the Home inline row).
    pub fn discard_recovery(&mut self, index: usize) {
        if self.busy() {
            return;
        }
        let Some(entry) = self.recoveries.get(index).cloned() else {
            return;
        };
        self.recovery_choice_pending = true;
        self.send(Job::DiscardRecovery(entry.snapshot));
    }
    /// Discard older recovery snapshots past the read limit.
    pub fn discard_older_recoveries(&mut self) {
        if self.busy() || self.older_recoveries.is_empty() {
            return;
        }
        self.recovery_choice_pending = true;
        self.send(Job::DiscardOlder(self.older_recoveries.clone()));
    }
    /// Defer pending recovery snapshots for the next launch without deleting them.
    pub fn keep_recoveries_for_later(&mut self) {
        self.recoveries.clear();
        self.older_recoveries.clear();
        self.recovery_selected = 0;
    }
    /// The latest file message, with its severity said explicitly.
    pub fn take_status(&mut self) -> Option<(Level, String)> {
        self.status.take()
    }

    /// The engine holds a new document: opened from `path` (whose bytes
    /// had `identity`), new, or `recovered`. Path, saved state, disk
    /// identity and the recovery snapshot change together.
    pub fn adopt(
        &mut self,
        engine: &Engine,
        path: Option<PathBuf>,
        identity: Option<DiskIdentity>,
        recovered: bool,
    ) -> Outcome<()> {
        self.controller
            .adopt(engine.revision(), path, identity, recovered)?;
        self.save_generation = self.save_generation.saturating_add(1);
        if !recovered {
            self.restored_source = None;
            self.restored_origin = None;
        }
        self.not_saved = None;
        self.quit_export_prompt = false;
        self.captured = None;
        self.multi_snapshot = None;
        self.captured_multi = None;
        self.multi_snapshot_key = None;
        self.workspace_dirty = false;
        self.document = engine.document().clone();
        self.saved_document = (!recovered).then(|| self.document.clone());
        self.model_export.document_opened();
        self.studio_render_export.document_opened();
        self.changed_at = self.now;
        self.clear_recovery(false);
        Ok(())
    }
    /// The window's file, as the engine is lent with it
    /// ([`sparksmith_automation::Session::lend_file`]): a lent session may
    /// open or start a project only when nothing is unsaved, and none of
    /// the three while this workflow runs or asks about a file.
    pub fn host_file(&self) -> HostFile {
        HostFile {
            path: self.controller.path.clone(),
            identity: self.controller.disk,
            unsaved: self.controller.unsaved.clone(),
            kept: self.controller.saved_revision(),
            busy: self.busy() || self.prompting(),
            ..HostFile::default()
        }
    }

    /// Take on what a lent session did to the window's file, in order
    /// (review finding 8): this workflow stays the one owner of the file,
    /// its saved state and the recovery snapshot.
    pub fn hosted(&mut self, engine: &Engine, changes: Vec<FileChange>) -> Outcome<()> {
        for change in changes {
            match change {
                FileChange::Opened {
                    path,
                    identity,
                    revision,
                    ..
                } => {
                    self.controller
                        .adopt(revision, Some(path), Some(identity), false)?;
                    self.save_generation = self.save_generation.saturating_add(1);
                    self.adopted(engine, revision);
                }
                FileChange::New { revision } => {
                    self.controller.adopt(revision, None, None, false)?;
                    self.save_generation = self.save_generation.saturating_add(1);
                    self.adopted(engine, revision);
                }
                FileChange::Saved {
                    path,
                    identity,
                    revision,
                } => {
                    let stamp = Stamp {
                        epoch: self.controller.current.epoch,
                        workspace_generation: self.controller.current.workspace_generation,
                        revision,
                    };
                    self.controller.path = Some(path);
                    self.controller.disk = Some(identity);
                    self.controller.unsaved = None;
                    self.controller.saved = Some(stamp);
                    self.save_generation = self.save_generation.saturating_add(1);
                    self.saved_document =
                        (revision == engine.revision()).then(|| engine.document().clone());
                    if revision == engine.revision() {
                        self.clear_recovery(false);
                    }
                }
                // The call that was refused says so to whoever made it.
                FileChange::Refused { unsaved } => self.controller.unsaved = unsaved,
            }
        }
        self.observe(engine, self.now);
        Ok(())
    }

    /// A lent session replaced the document, which the file at `revision`
    /// (or none, for a new project) holds.
    fn adopted(&mut self, engine: &Engine, revision: u64) {
        self.restored_origin = None;
        self.restored_source = None;
        self.quit_export_prompt = false;
        self.captured = None;
        self.multi_snapshot = None;
        self.captured_multi = None;
        self.multi_snapshot_key = None;
        self.workspace_dirty = false;
        self.document = engine.document().clone();
        self.saved_document = (revision == engine.revision()).then(|| self.document.clone());
        self.model_export.document_opened();
        self.studio_render_export.document_opened();
        self.changed_at = self.now;
        self.clear_recovery(false);
    }

    /// The app is ending without a Save or Don't Save answer (a signal, or a
    /// system quit that did not ask): write unsaved work to this session's
    /// recovery snapshot, so the next launch offers it. It is written here
    /// and not on the file worker, so no save or open holds it up, and
    /// waited for until
    /// it is there, however long that takes.
    /// `say` is told what it waits for. Whether there was work to keep.
    pub fn keep_for_recovery(&mut self, say: &mut dyn FnMut(&str)) -> Outcome<bool> {
        if self.closed || !self.controller.dirty() {
            return Ok(false);
        }
        if self.controller.recovered.as_ref() == Some(&self.controller.current) {
            return Ok(true);
        }
        let origin = self.controller.path.clone();
        let multi = self.current_epoch_multi_snapshot();
        self.recovery
            .end_with(&self.document, multi.as_ref(), origin.as_deref(), say)?;
        self.controller.recovered = Some(self.controller.current.clone());
        // This session holds the restored work in its own snapshot now.
        let epoch = self.controller.current.epoch;
        if let Some((_, source)) = self.restored_source.take_if(|(e, _)| *e == epoch)
            && let Ok(directory) = &self.recovery.directory
            && let Err(error) = recovery::remove_entry(directory, &source)
        {
            say(&format!(
                "The recovery copy this work was restored from stays: {error}"
            ));
        }
        Ok(true)
    }
    fn send(&mut self, job: Job) {
        if let Job::Write(ticket, path, ..) | Job::WriteFolder(ticket, path, ..) = &job {
            self.writing = Some(ticket.id);
            self.access = (self.now, path.clone());
        }

        if let Err(error) = self.sender.send(job) {
            self.controller.flight = None;
            self.controller.recovery_flight = None;
            self.status = Some((Level::Error, error.to_string()));
        }
    }
    fn begin(&mut self, kind: Kind, continuation: Option<Transition>) -> Option<Ticket> {
        match self.controller.start(kind, continuation) {
            Ok(ticket) => {
                self.captured = Some(self.document.clone());
                self.captured_multi = self.current_epoch_multi_snapshot();
                Some(ticket)
            }
            Err(error) => {
                self.status = Some((Level::Error, error));
                None
            }
        }
    }
    pub fn open_studio_render(
        &mut self,
        backdrop: crate::lighting::StudioBackdrop,
        studio_preset: crate::pcb_renderer::StudioPreset,
        camera: Option<sparksmith_solidcraft::viewport::Camera>,
    ) {
        if self.busy() || self.prompting() {
            return;
        }
        self.studio_render_export
            .open(backdrop, studio_preset, camera);
    }

    pub fn request(&mut self, action: Action) {
        if matches!(action, Action::Close) && self.closed {
            return;
        }
        if matches!(action, Action::Close) && self.controller.prompt.is_none() {
            if self.busy() {
                // A save or a file panel is still open: quit once it ends.
                self.close_pending = true;
                return;
            }
            // The startup recovery question is kept on disk for the next
            // launch, as "Keep for later" does.
            self.recoveries.clear();
            self.older_recoveries.clear();
            if !self.dirty() && self.export_running() {
                // Quitting would abort a running 3D/studio export on a clean board:
                // confirm with the person before stopping it.
                self.quit_export_prompt = true;
                return;
            }
        }
        if self.busy() || self.prompting() {
            return;
        }
        match action {
            Action::Save => self.save(false, None),
            Action::SaveAs => self.save(true, None),
            Action::SaveAsFolder => {
                if let Some(ticket) = self.begin(Kind::SaveAsFolder, None) {
                    self.pick(ticket, Kind::SaveAsFolder);
                }
            }
            Action::ShareZip => {
                if let Some(ticket) = self.begin(Kind::ShareZip, None) {
                    self.pick(ticket, Kind::ShareZip);
                }
            }
            Action::Export => self.model_export.open(),
            Action::ExportSchematicPdf => {
                if let Some(ticket) = self.begin(Kind::SchematicPdf, None) {
                    self.pick(ticket, Kind::SchematicPdf);
                }
            }
            action => {
                let transition = match action {
                    Action::New => Transition::New,
                    Action::Open => Transition::Open(None),
                    Action::OpenPath(path) => Transition::Open(Some(path)),
                    Action::OpenCopy(path) => Transition::OpenCopy(path),

                    _ => Transition::Close,
                };
                if let Some(transition) = self.controller.request(transition) {
                    self.proceed(transition);
                }
            }
        }
    }
    fn proceed(&mut self, transition: Transition) {
        match transition {
            Transition::New => match new_project() {
                Ok((engine, said)) => {
                    let for_run = self.run_new == RunNew::Asking;
                    if for_run {
                        self.run_new = RunNew::Ended(Ok(()));
                    }
                    if let Some(said) = said {
                        self.status = Some((Level::Warning, said));
                    }
                    self.effects.push(Effect::Replace {
                        document: Box::new(engine.to_file()),
                        path: None,
                        identity: None,
                        recovered: false,
                        saved: None,
                        for_run,
                    });
                }
                Err(error) => {
                    if self.run_new == RunNew::Asking {
                        self.run_new = RunNew::Ended(Err(error.clone()));
                    }
                    self.status = Some((Level::Error, error));
                }
            },
            Transition::Open(path) => {
                if let Some(ticket) = self.begin(Kind::Open, None) {
                    if let Some(path) = path {
                        match absolute_path(path.clone()) {
                            Ok(path) => self.send(Job::Read(ticket, path, false)),
                            Err(error) => {
                                self.controller.cancel(&ticket, Kind::Open);
                                self.last_open_outcome = Some(OpenPathOutcome::Failed {
                                    path,
                                    error: error.clone(),
                                });
                                self.status = Some((Level::Error, error));
                            }
                        }
                    } else {
                        self.pick(ticket, Kind::Open);
                    }
                }
            }
            Transition::OpenCopy(path) => {
                if let Some(ticket) = self.begin(Kind::Open, None) {
                    match absolute_path(path) {
                        Ok(path) => self.send(Job::Read(ticket, path, true)),
                        Err(error) => {
                            self.controller.cancel(&ticket, Kind::Open);
                            self.status = Some((Level::Error, error));
                        }
                    }
                }
            }

            Transition::Close => self.clear_recovery(true),
        }
    }
    fn save(&mut self, save_as: bool, continuation: Option<Transition>) {
        let Some(ticket) = self.begin(Kind::Save, continuation) else {
            return;
        };
        if !save_as && let Some(path) = self.controller.path.clone() {
            let expected = self.controller.disk;
            self.write(ticket, path, expected, WriteProtected::Refuse);
        } else {
            self.pick(ticket, Kind::Save);
        }
    }
    /// Write the captured document to `path`.
    fn write(
        &mut self,
        ticket: Ticket,
        path: PathBuf,
        expected: Option<DiskIdentity>,
        protected: WriteProtected,
    ) {
        let Some(document) = self.captured.clone() else {
            return;
        };
        let multi = self.captured_multi.clone();
        let unsaved = self.controller.unsaved.clone();
        self.send(Job::Write(
            ticket, path, document, multi, expected, unsaved, protected,
        ));
    }
    /// What a save to `path` may replace: the window's own file only while
    /// it holds what was opened or saved here, any other whatever it holds.
    fn expected_at(&self, path: &Path) -> Option<DiskIdentity> {
        self.controller
            .path
            .as_deref()
            .filter(|own| sparksmith_io::same_file(own, path))
            .and(self.controller.disk)
    }
    /// A refused save's dialog: Try again (Replace, for a write-protected
    /// file), Save As or Cancel. A question the save was the answer to
    /// (quitting, opening) goes on with it.
    fn not_saved_dialog(&mut self, ctx: &egui::Context, refused: NotSaved) {
        let mut choice = None;
        ui_kit::Window::new(
            egui::Id::unique("file-not-saved"),
            "status_warning",
            if refused.pdf.is_some() {
                "The PDF was not written"
            } else {
                "The project was not saved"
            },
        )
        .required()
        .show_body(ctx, |ui| {
            dialog_body(ui, |ui| {
                crate::kit::note(ui, &refused.said);
                if refused.protected {
                    crate::kit::note(ui, REPLACE_PROTECTED);
                }
                crate::kit::actions(ui, |ui| {
                    if refused.protected {
                        if crate::kit::primary(ui, SAVE_AS, true).clicked() {
                            choice = Some(NotSavedChoice::SaveAs);
                        }
                        if ui_kit::button(ui, "Replace", Button::Normal).clicked() {
                            choice = Some(NotSavedChoice::Write(WriteProtected::Replace));
                        }
                    } else {
                        if crate::kit::primary(ui, "Try again", true).clicked() {
                            choice = Some(NotSavedChoice::Write(WriteProtected::Refuse));
                        }
                        if ui_kit::button(ui, SAVE_AS, Button::Normal).clicked() {
                            choice = Some(NotSavedChoice::SaveAs);
                        }
                    }
                    if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                        choice = Some(NotSavedChoice::Cancel);
                    }
                });
            });
        });
        let Some(choice) = choice else {
            return;
        };
        self.not_saved = None;
        match choice {
            NotSavedChoice::Write(protected) if refused.pdf.is_some() => {
                if let Some(project) = refused.pdf
                    && let Some(ticket) = self.begin(Kind::SchematicPdf, None)
                {
                    self.send(Job::SchematicPdf(ticket, refused.path, project, protected));
                }
            }
            NotSavedChoice::SaveAs if refused.pdf.is_some() => {
                self.request(Action::ExportSchematicPdf);
            }
            NotSavedChoice::Write(protected) => {
                let next = self.controller.prompt.take();
                if let Some(ticket) = self.begin(Kind::Save, next) {
                    let expected = self.expected_at(&refused.path);
                    self.write(ticket, refused.path, expected, protected);
                }
            }
            NotSavedChoice::SaveAs => {
                let next = self.controller.prompt.take();
                self.save(true, next);
            }
            NotSavedChoice::Cancel => {}
        }
    }
    /// The folder and file name the project's save panel proposes: its
    /// own file's, else (a restored session) the file it was restored
    /// from, else the project's name in the last folder used.
    fn save_proposal(&self) -> (&Path, String) {
        let origin = self.unsaved_origin();
        let folder = origin.and_then(Path::parent).unwrap_or(&self.folder);
        let name = proposed_file_name(
            self.controller.path.as_deref().or(origin),
            &self.document.project.name,
        );
        (folder, name)
    }
    fn pick(&mut self, ticket: Ticket, kind: Kind) {
        let (folder, filename) = self.save_proposal();
        let dialog = self.picker.clone().set_directory(folder);
        let dialog = if kind == Kind::Export {
            let format = self.model_export.format;
            let extension = format.extension();
            dialog
                .set_title(format!("Export PCB as {}", format.label()))
                .set_file_name(format!("board.{extension}"))
                .add_filter(format!("{} model", format.label()), &[extension])
        } else if kind == Kind::StudioRender {
            dialog
                .set_title("Export Studio Render (PNG)")
                .set_file_name("studio-render.png")
                .add_filter("PNG image", &["png"])
        } else if kind == Kind::SchematicPdf {
            dialog
                .set_title("Export schematic PDF")
                .set_file_name("schematic.pdf")
                .add_filter("PDF document", &["pdf"])
        } else if kind == Kind::SaveAsFolder {
            dialog
                .set_title("Save project as folder (Git)")
                .set_file_name(&filename)
                .add_filter(
                    concat!(sparksmith_core::product_name!(), " folder project"),
                    &["sparksmith", "SPARKSMITH"],
                )
        } else if kind == Kind::ShareZip {
            dialog
                .set_title("Share project as single file (.sparksmith)")
                .set_file_name(&filename)
                .add_filter(
                    concat!(sparksmith_core::product_name!(), " project"),
                    &["sparksmith", "SPARKSMITH"],
                )
        } else {
            dialog
                .set_title(if kind == Kind::Open {
                    concat!("Open ", sparksmith_core::product_name!(), " project")
                } else {
                    concat!("Save ", sparksmith_core::product_name!(), " project")
                })
                .set_file_name(&filename)
                .add_filter(
                    concat!(sparksmith_core::product_name!(), " project"),
                    &["sparksmith", "SPARKSMITH"],
                )
        };
        // Construct the parented native future on the event thread, just as
        // Solidcraft services do. Awaiting it does not block egui or file I/O.
        type Picking =
            std::pin::Pin<Box<dyn std::future::Future<Output = Option<rfd::FileHandle>> + Send>>;
        let future: Picking = if kind == Kind::Open {
            Box::pin(dialog.pick_file())
        } else {
            Box::pin(dialog.save_file())
        };
        let events = self.event_sender.clone();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let started = std::time::Instant::now();
            let picked = pollster::block_on(future).map(|handle| handle.path().to_path_buf());
            if picked.is_none()
                && cfg!(target_os = "linux")
                && started.elapsed() < Duration::from_millis(200)
            {
                let _ = events.send(Event::PickerUnavailable(ticket, kind));
            } else {
                let _ = events.send(Event::Picked(ticket, kind, picked));
            }
        }));
    }
    /// Pick a KiCad project, board, or schematic file to import
    /// (`.kicad_pro`, `.kicad_pcb`, `.kicad_sch`).
    pub fn pick_kicad(&self) -> Receiver<Option<PathBuf>> {
        let dialog = self
            .picker
            .clone()
            .set_directory(&self.folder)
            .set_title("Import KiCad project")
            .add_filter(
                "KiCad project",
                &[
                    "kicad_pro",
                    "kicad_pcb",
                    "kicad_sch",
                    "KICAD_PRO",
                    "KICAD_PCB",
                    "KICAD_SCH",
                ],
            );
        let future = dialog.pick_file();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let picked = pollster::block_on(future).map(|handle| handle.path().to_path_buf());
            let _ = sender.send(picked);
        }));
        receiver
    }
    /// Save As directly to `path` without opening the native picker (used by tests).
    #[cfg(test)]
    pub(crate) fn save_as_to(&mut self, path: PathBuf) {
        if self.busy() || self.prompting() {
            return;
        }
        if let Some(ticket) = self.begin(Kind::Save, None) {
            let expected = self.expected_at(&path);
            self.write(ticket, path, expected, WriteProtected::Refuse);
        }
    }
    /// Save as an F4 git-friendly folder project directly to `path` (used by tests).
    #[cfg(test)]
    pub(crate) fn save_as_folder_to(&mut self, path: PathBuf) {
        if self.busy() || self.prompting() {
            return;
        }
        if let Some(ticket) = self.begin(Kind::SaveAsFolder, None)
            && let Some(document) = self.captured.clone()
        {
            let multi = self.captured_multi.clone();
            self.send(Job::WriteFolder(ticket, path, document, multi));
        }
    }
    /// Share a single-file deterministic `.sparksmith` ZIP copy directly to `path` (used by tests).
    #[cfg(test)]
    pub(crate) fn share_zip_to(&mut self, path: PathBuf) {
        if self.busy() || self.prompting() {
            return;
        }
        if let Some(ticket) = self.begin(Kind::ShareZip, None)
            && let Some(document) = self.captured.clone()
        {
            let multi = self.captured_multi.clone();
            self.send(Job::ShareZip(ticket, path, document, multi));
        }
    }
    /// Pick an SVG drawing to import, with the same parented native picker.
    /// The answer (None when cancelled) arrives on the returned channel;
    /// the caller reads the file off the UI thread.
    pub fn pick_svg(&self) -> Receiver<Option<PathBuf>> {
        let dialog = self
            .picker
            .clone()
            .set_directory(&self.folder)
            .set_title("Import SVG drawing")
            .add_filter("SVG drawing", &["svg", "SVG"]);
        let future = dialog.pick_file();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let picked = pollster::block_on(future).map(|handle| handle.path().to_path_buf());
            let _ = sender.send(picked);
        }));
        receiver
    }
    /// Pick one project for a workflow's project field, with the same
    /// parented native picker: a file of one of `picker`'s extensions, or a
    /// folder. The path (none when cancelled) arrives on the returned
    /// channel.
    pub fn pick_project(
        &self,
        picker: &crate::workflow_cards::ProjectPicker,
    ) -> Receiver<Option<PathBuf>> {
        let dialog = self.picker.clone().set_directory(&self.folder);
        let future: std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<rfd::FileHandle>> + Send>,
        > = match picker.mode {
            crate::workflow_cards::PickMode::Folder => Box::pin(
                dialog
                    .set_title("Choose the project's folder")
                    .pick_folder(),
            ),
            crate::workflow_cards::PickMode::File => {
                let extensions: Vec<String> = picker
                    .extensions
                    .iter()
                    .flat_map(|e| [e.to_ascii_lowercase(), e.to_ascii_uppercase()])
                    .collect();
                Box::pin(
                    dialog
                        .set_title("Choose the project")
                        .add_filter("Project", &extensions)
                        .pick_file(),
                )
            }
        };
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let picked = pollster::block_on(future).map(|handle| handle.path().to_path_buf());
            let _ = sender.send(picked);
        }));
        receiver
    }
    /// Pick files for a workflow's file input of the media types it
    /// `accept`s (PDF datasheets, SVG artwork), with the same parented native
    /// picker; the paths (none when cancelled) arrive on the returned
    /// channel.
    pub fn pick_files(&self, accept: &[String]) -> Receiver<Vec<PathBuf>> {
        let svg = accept.iter().any(|a| a == "image/svg+xml");
        let pdf = accept.is_empty() || accept.iter().any(|a| a == "application/pdf");
        let mut dialog =
            self.picker
                .clone()
                .set_directory(&self.folder)
                .set_title(if svg && !pdf {
                    "Choose artwork"
                } else {
                    "Choose datasheets"
                });
        if pdf {
            dialog = dialog.add_filter("PDF document", &["pdf", "PDF"]);
        }
        if svg {
            dialog = dialog.add_filter("SVG image", &["svg", "SVG"]);
        }
        let future = dialog.pick_files();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let picked = pollster::block_on(future)
                .unwrap_or_default()
                .iter()
                .map(|handle| handle.path().to_path_buf())
                .collect();
            let _ = sender.send(picked);
        }));
        receiver
    }
    fn clear_recovery(&mut self, close: bool) {
        let ticket = if close {
            self.begin(Kind::Close, None)
        } else {
            self.controller.allocate().ok()
        };
        if let Some(ticket) = ticket {
            self.controller.recovery_flight = Some(ticket.clone());
            self.send(Job::ClearRecovery(ticket, close));
        }
    }
    pub fn tick(&mut self, ctx: &egui::Context) -> Vec<Effect> {
        while let Ok(event) = self.receiver.try_recv() {
            self.receive(event);
        }
        self.model_export.poll(self.now, &self.document.project);
        if let Some(status) = self.model_export.take_status() {
            self.status = Some(status);
        }
        self.studio_render_export
            .poll(self.now, &self.document.project);
        if let Some(status) = self.studio_render_export.take_status() {
            self.status = Some(status);
        }
        if self.close_pending && !self.busy() {
            self.close_pending = false;
            self.request(Action::Close);
        }
        if self.quit_export_prompt && !self.export_running() {
            self.quit_export_prompt = false;
            self.request(Action::Close);
        }
        // Once closing (Don't Save), no new snapshot brings the work back.
        if self.controller.dirty()
            && !self.closed
            && !self.prompting()
            && self.controller.recovery_flight.is_none()
            && self.controller.recovered.as_ref() != Some(&self.controller.current)
            && self.now >= self.recovery_retry_at
        {
            // Two quiet seconds, or at most the maximum interval since the
            // first edit no snapshot holds.
            let idle = SNAPSHOT_IDLE - (self.now - self.changed_at);
            let bound = self.unkept_since.map_or(f64::INFINITY, |since| {
                MAX_SNAPSHOT_INTERVAL - (self.now - since)
            });
            let wait = idle.min(bound).max(0.0);
            if wait == 0.0 {
                if let Ok(ticket) = self.controller.allocate() {
                    self.unkept_since = None;
                    self.controller.recovery_flight = Some(ticket.clone());
                    let multi = self.current_epoch_multi_snapshot();
                    self.send(Job::Recover(
                        ticket,
                        self.document.clone(),
                        multi,
                        self.controller.path.clone(),
                    ));
                }
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64(wait));
            }
        }
        if self.busy() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        std::mem::take(&mut self.effects)
    }
    fn receive(&mut self, event: Event) {
        match event {
            Event::Startup(result) => match result {
                Ok(listing) => {
                    self.recoveries = listing.entries;
                    self.older_recoveries = listing.older;
                }
                Err(error) => self.status = Some((Level::Error, error)),
            },
            Event::PickerUnavailable(ticket, kind) => {
                if !self
                    .controller
                    .flight
                    .as_ref()
                    .is_some_and(|f| f.ticket == ticket && f.kind == kind)
                {
                    return;
                }
                self.controller.cancel(&ticket, kind);
                self.captured = None;
                self.status = Some((
                    Level::Warning,
                    "System file picker is unavailable (no desktop portal). Pass a file path on the command line or enter paths directly in dialogs."
                        .into(),
                ));
            }
            Event::Picked(ticket, kind, path) => {
                if !self
                    .controller
                    .flight
                    .as_ref()
                    .is_some_and(|f| f.ticket == ticket && f.kind == kind)
                {
                    return;
                }
                let Some(path) = path else {
                    self.controller.cancel(&ticket, kind);
                    self.captured = None;
                    self.status = Some((Level::Info, "File selection cancelled".into()));
                    return;
                };
                let path = match absolute_path(path) {
                    Ok(path)
                        if matches!(
                            kind,
                            Kind::Save
                                | Kind::SaveAsFolder
                                | Kind::ShareZip
                                | Kind::Export
                                | Kind::StudioRender
                                | Kind::SchematicPdf
                        ) =>
                    {
                        let path = chosen(path);
                        if matches!(kind, Kind::Save | Kind::SaveAsFolder | Kind::ShareZip) {
                            with_project_extension(path)
                        } else {
                            path
                        }
                    }
                    Ok(path) => path,
                    Err(error) => {
                        self.controller.cancel(&ticket, kind);
                        self.status = Some((Level::Error, error));
                        return;
                    }
                };
                if let Some(parent) = path.parent() {
                    self.folder = parent.to_path_buf();
                }
                match kind {
                    // Save As: the person chose the file, and its panel
                    // asked before replacing one. The window's own file,
                    // under any spelling, is replaced only while it holds
                    // what this window opened or saved (review finding 16).
                    Kind::Save => {
                        let expected = self.expected_at(&path);
                        self.write(ticket, path, expected, WriteProtected::Refuse);
                    }
                    Kind::SaveAsFolder => {
                        if let Some(document) = self.captured.clone() {
                            let multi = self.captured_multi.clone();
                            self.send(Job::WriteFolder(ticket, path, document, multi));
                        }
                    }
                    Kind::ShareZip => {
                        if let Some(document) = self.captured.clone() {
                            let multi = self.captured_multi.clone();
                            self.send(Job::ShareZip(ticket, path, document, multi));
                        }
                    }
                    Kind::Open if ticket.stamp == self.controller.current => {
                        self.send(Job::Read(ticket, path, false))
                    }

                    Kind::Export if ticket.stamp == self.controller.current => {
                        // The export runs on its own thread: the file
                        // workflow is free again at once.
                        let _ = self.controller.take_flight(&ticket, Kind::Export);
                        if let Some(document) = self.captured.take() {
                            self.model_export.start(document.project, path);
                        }
                    }
                    Kind::StudioRender if ticket.stamp == self.controller.current => {
                        let _ = self.controller.take_flight(&ticket, Kind::StudioRender);
                        if let Some(document) = self.captured.take() {
                            self.studio_render_export.start(document.project, path);
                        }
                    }
                    Kind::SchematicPdf if ticket.stamp == self.controller.current => {
                        if let Some(document) = self.captured.as_ref() {
                            let project = Arc::clone(&document.project);
                            let refuse = WriteProtected::Refuse;
                            self.send(Job::SchematicPdf(ticket, path, project, refuse));
                        }
                    }
                    _ => {
                        self.controller.cancel(&ticket, kind);
                        self.status = Some((
                            Level::Warning,
                            "The document changed while choosing a file. Please try again.".into(),
                        ));
                    }
                }
            }
            Event::Written(ticket, path, result) => match result {
                Ok(Wrote::InUse(in_use)) => {
                    let said = in_use.to_string();
                    if ticket.stamp.epoch == self.controller.current.epoch {
                        self.controller.unsaved = in_use.copy;
                    }
                    self.controller.cancel(&ticket, Kind::Save);
                    if self.run_save == RunSave::Asking {
                        self.run_save = RunSave::Ended(Err(said.clone()));
                    }
                    self.status = Some((Level::Error, said.clone()));
                    self.not_saved = Some(NotSaved {
                        path,
                        said,
                        protected: false,
                        pdf: None,
                    });
                }
                Ok(Wrote::Protected(said)) => {
                    self.controller.cancel(&ticket, Kind::Save);
                    if self.run_save == RunSave::Asking {
                        self.run_save = RunSave::Ended(Err(said.clone()));
                    }
                    self.status = Some((Level::Error, said.clone()));
                    self.not_saved = Some(NotSaved {
                        path,
                        said,
                        protected: true,
                        pdf: None,
                    });
                }
                Ok(wrote) => {
                    // A conflict kept both versions: this document is in
                    // the new file, which is the window's file from now on.
                    // The first case's document is the one the file holds,
                    // with what a first save gave it.
                    let (path, identity, saved, conflict) = match wrote {
                        Wrote::Saved(saved) => (
                            path,
                            saved.identity,
                            Some((saved.document, saved.first)),
                            None,
                        ),
                        Wrote::Kept(conflict) => (
                            conflict.kept.clone(),
                            conflict.identity,
                            None,
                            Some(sparksmith_io::Error::Conflict(conflict).to_string()),
                        ),
                        // Answered above.
                        Wrote::InUse(_) | Wrote::Protected(_) => return,
                    };
                    if let Some((current, continuation)) =
                        self.controller.saved(&ticket, path.clone(), identity)
                    {
                        self.save_generation = self.save_generation.saturating_add(1);
                        let captured = self.captured.take();
                        self.captured_multi = None;
                        let given = match saved {
                            Some((document, given)) => {
                                self.saved_document = Some(document);
                                given
                            }
                            None => {
                                self.saved_document = captured;
                                FirstSave::default()
                            }
                        };
                        self.status = Some(match conflict {
                            Some(conflict) => (Level::Warning, conflict),
                            None if current => (Level::Ok, format!("Saved {}", path.display())),
                            None => (
                                Level::Ok,
                                format!(
                                    "Saved captured version to {}; newer edits remain unsaved",
                                    path.display()
                                ),
                            ),
                        });
                        if current {
                            self.workspace_dirty = false;
                            self.clear_recovery(false);
                            self.saved_thumbnail_path = Some(path.clone());
                            self.effects.push(Effect::Saved);
                        }
                        if self.run_save == RunSave::Asking {
                            self.run_save = RunSave::Ended(Ok(path.clone()));
                        }
                        if !given.is_empty() {
                            self.effects.push(Effect::FirstSave {
                                given,
                                saved: current,
                            });
                        }
                        if let Some(transition) = continuation {
                            self.proceed(transition);
                        }
                    }
                }
                Err(error) => {
                    self.controller.cancel(&ticket, Kind::Save);
                    if self.run_save == RunSave::Asking {
                        self.run_save = RunSave::Ended(Err(format!("Save failed: {error}")));
                    }
                    self.status = Some((Level::Error, format!("Save failed: {error}")));
                }
            },
            Event::FolderWritten(ticket, path, result) => match result {
                Ok(saved) => {
                    if let Some((current, continuation)) = self.controller.saved_as(
                        &ticket,
                        Kind::SaveAsFolder,
                        path.clone(),
                        saved.identity,
                    ) {
                        self.save_generation = self.save_generation.saturating_add(1);
                        self.captured = None;
                        self.captured_multi = None;
                        self.saved_document = Some(saved.document);
                        self.status = Some(if current {
                            (Level::Ok, format!("Saved folder {}", path.display()))
                        } else {
                            (
                                Level::Ok,
                                format!(
                                    "Saved captured folder to {}; newer edits remain unsaved",
                                    path.display()
                                ),
                            )
                        });
                        if current {
                            self.workspace_dirty = false;
                            self.clear_recovery(false);
                            self.saved_thumbnail_path = Some(path.clone());
                            self.effects.push(Effect::Saved);
                        }
                        if !saved.first.is_empty() {
                            self.effects.push(Effect::FirstSave {
                                given: saved.first,
                                saved: current,
                            });
                        }
                        if let Some(transition) = continuation {
                            self.proceed(transition);
                        }
                    }
                }
                Err(error) => {
                    self.controller.cancel(&ticket, Kind::SaveAsFolder);
                    self.captured = None;
                    self.status = Some((Level::Error, format!("Save as folder failed: {error}")));
                }
            },
            Event::ZipShared(ticket, path, result) => {
                let _ = self.controller.take_flight(&ticket, Kind::ShareZip);
                self.captured = None;
                self.status = Some(match result {
                    Ok(()) => (
                        Level::Ok,
                        format!("Shared single-file copy to {}", path.display()),
                    ),
                    Err(error) => (
                        Level::Error,
                        format!("Share as single file failed: {error}"),
                    ),
                });
            }
            Event::Read(ticket, path, as_copy, result) => {
                if !self.controller.accept(&ticket, Kind::Open) {
                    if !as_copy {
                        self.last_open_outcome = Some(OpenPathOutcome::Canceled { path });
                    }
                    self.status = Some((
                        Level::Warning,
                        "Open cancelled because the current document changed".into(),
                    ));
                    return;
                }
                match result {
                    Ok((mut multi, identity)) => {
                        if as_copy {
                            clear_project_id_for_copy(&mut multi);
                        }
                        if multi.is_default_single_board()
                            && let Some(doc) =
                                multi.board(sparksmith_core::format::DEFAULT_BOARD_ID)
                        {
                            self.effects.push(Effect::Replace {
                                document: Box::new(doc.clone()),
                                path: (!as_copy).then_some(path),
                                identity: (!as_copy).then_some(identity),
                                recovered: false,
                                saved: None,
                                for_run: false,
                            });
                        } else {
                            self.effects.push(Effect::ReplaceMultiBoard {
                                multi,
                                active_board_id: None,
                                path: (!as_copy).then_some(path),
                                identity: (!as_copy).then_some(identity),
                                recovered: false,
                                for_run: false,
                            });
                        }
                    }
                    Err(error) => {
                        if !as_copy {
                            self.last_open_outcome = Some(OpenPathOutcome::Failed {
                                path,
                                error: error.clone(),
                            });
                        }
                        self.status = Some((Level::Error, format!("Open failed: {error}")))
                    }
                }
            }

            Event::PdfExported(ticket, path, project, result) => {
                let current = self.controller.accept(&ticket, Kind::SchematicPdf);
                self.status = Some(match result {
                    Ok(Printed::Protected(said)) => {
                        self.not_saved = Some(NotSaved {
                            path,
                            said: said.clone(),
                            protected: true,
                            pdf: Some(project),
                        });
                        (Level::Error, said)
                    }
                    Ok(Printed::Pages(pages)) if current => (
                        Level::Ok,
                        format!(
                            "Printed {} to {}",
                            crate::kit::counted(pages, "sheet", "sheets"),
                            path.display()
                        ),
                    ),
                    Ok(Printed::Pages(pages)) => (
                        Level::Warning,
                        format!(
                            "Printed {} to {}; the document has changed",
                            crate::kit::counted(pages, "captured sheet", "captured sheets"),
                            path.display()
                        ),
                    ),
                    Err(error) => (Level::Error, format!("PDF export failed: {error}")),
                });
            }
            Event::Recovered(ticket, removed, close, result) => {
                // This session now holds the restored work in its own
                // snapshot: the restored session file is no longer needed.
                if result.is_ok()
                    && !removed
                    && ticket.stamp == self.controller.current
                    && self
                        .restored_source
                        .as_ref()
                        .is_some_and(|(epoch, _)| *epoch == ticket.stamp.epoch)
                    && let Some((_, source)) = self.restored_source.take()
                {
                    self.send(Job::DiscardRecovery(source));
                }
                self.controller
                    .finish_recovery(&ticket, result.is_ok(), removed);
                if close {
                    let current = self.controller.accept(&ticket, Kind::Close);
                    if current && result.is_ok() {
                        self.closed = true;
                        // An export still running writes nothing.
                        self.model_export.stop();
                        self.studio_render_export.stop();
                        self.effects.push(Effect::Close);
                    } else if result.is_ok() {
                        self.controller.prompt = Some(Transition::Close);
                    }
                }
                if let Err(error) = result {
                    self.status = Some((Level::Error, format!("Recovery failed: {error}")));
                    self.recovery_retry_at = self.now + 10.0;
                }
            }
            Event::Restored(ticket, result) => {
                self.recovery_choice_pending = false;
                if !self.controller.accept(&ticket, Kind::Restore) {
                    self.status = Some((
                        Level::Warning,
                        "Restore cancelled because the current document changed".into(),
                    ));
                    return;
                }
                match result {
                    Ok(restored) => {
                        let (record, snapshot, saved) = *restored;
                        let Some(epoch) = self.controller.current.epoch.checked_add(1) else {
                            self.status =
                                Some((Level::Error, "Document identity exhausted".into()));
                            return;
                        };
                        self.restored_origin = record.original_path;
                        self.recoveries
                            .retain(|e| e.snapshot.path() != snapshot.path());
                        self.recovery_selected = 0;
                        self.restored_source = Some((epoch, snapshot));
                        if record.multi.is_default_single_board()
                            && let Some(doc) = record
                                .multi
                                .board(sparksmith_core::format::DEFAULT_BOARD_ID)
                        {
                            self.effects.push(Effect::Replace {
                                document: Box::new(doc.clone()),
                                path: None,
                                identity: None,
                                recovered: true,
                                saved: saved.map(Box::new),
                                for_run: false,
                            });
                        } else {
                            self.effects.push(Effect::ReplaceMultiBoard {
                                multi: Box::new(record.multi),
                                active_board_id: record.active_board_id,
                                path: None,
                                identity: None,
                                recovered: true,
                                for_run: false,
                            });
                        }
                    }
                    Err(error) => {
                        self.status = Some((Level::Error, format!("Restore failed: {error}")))
                    }
                }
            }
            Event::Discarded(snapshot, result) => {
                self.recovery_choice_pending = false;
                match result {
                    Ok(()) => self.recoveries.retain(|e| e.snapshot != snapshot),
                    Err(error) => self.status = Some((Level::Error, error)),
                }
            }
            Event::DiscardedOlder(removed, result) => {
                self.recovery_choice_pending = false;
                let removed: std::collections::BTreeSet<_> = removed.into_iter().collect();
                self.older_recoveries
                    .retain(|p| !removed.contains(p.path()));
                if let Err(error) = result {
                    self.status = Some((Level::Error, error));
                }
            }
        }
    }
    /// Unsaved-changes and startup-recovery prompts, in Solidcraft's system
    /// window chrome (tests).
    #[cfg(test)]
    pub fn dialogs(&mut self, ctx: &egui::Context) {
        self.dialogs_with_recovery(ctx, true);
    }
    /// Like [`Self::dialogs`], allowing the Home surface to present startup
    /// crash-recovery sessions inline instead of hiding Home behind a modal.
    pub fn dialogs_with_recovery(&mut self, ctx: &egui::Context, show_recovery_modal: bool) {
        if self.model_export.show(ctx) == Some(crate::model_export::Answer::Pick) {
            if self.busy() || self.prompting() {
                self.status = Some((
                    Level::Warning,
                    "Another file operation is still running".into(),
                ));
            } else if let Some(ticket) = self.begin(Kind::Export, None) {
                self.pick(ticket, Kind::Export);
            }
        }
        if self.studio_render_export.show(ctx) == Some(crate::studio_render_export::Answer::Pick) {
            if self.busy() || self.prompting() {
                self.status = Some((
                    Level::Warning,
                    "Another file operation is still running".into(),
                ));
            } else if let Some(ticket) = self.begin(Kind::StudioRender, None) {
                self.pick(ticket, Kind::StudioRender);
            }
        }
        if let Some(refused) = self.not_saved.clone() {
            self.not_saved_dialog(ctx, refused);
            return;
        }
        if self.quit_export_prompt {
            let mut stop_and_quit = false;
            let mut keep_waiting = false;
            ui_kit::Window::new(
                egui::Id::unique("file-quit-export"),
                "status_warning",
                "Export in progress — quit anyway?",
            )
            .required()
            .show_body(ctx, |ui| {
                dialog_body(ui, |ui| {
                    crate::kit::status(
                        ui,
                        "A 3D model or studio render export is still running. Quitting now will stop it and discard its output.",
                        crate::kit::Tone::Dim,
                    );
                    crate::kit::actions(ui, |ui| {
                        if crate::kit::primary(ui, "Keep waiting", true).clicked() {
                            keep_waiting = true;
                        }
                        if ui_kit::button(ui, "Stop export and quit", Button::DangerOutlined)
                            .clicked()
                        {
                            stop_and_quit = true;
                        }
                    });
                });
            });
            if keep_waiting {
                self.quit_export_prompt = false;
            } else if stop_and_quit {
                self.quit_export_prompt = false;
                self.proceed(Transition::Close);
            }
            return;
        }
        if let Some(transition) = &self.controller.prompt {
            let title = match transition {
                Transition::Close => "Save changes before quitting?",
                Transition::New | Transition::Open(_) | Transition::OpenCopy(_) => {
                    "Save changes before continuing?"
                }
            };
            let warn_export = matches!(transition, Transition::Close) && self.export_running();
            let mut choice = None;
            ui_kit::Window::new(egui::Id::unique("file-unsaved"), "status_warning", title)
                .required()
                .show_body(ctx, |ui| {
                    dialog_body(ui, |ui| {
                        crate::kit::status(
                            ui,
                            "The project or component draft has unsaved changes.",
                            crate::kit::Tone::Dim,
                        );
                        if warn_export {
                            crate::kit::note(
                                ui,
                                "A running export will be stopped if you quit before it finishes.",
                            );
                        }
                        if let Some((_, status)) = &self.status {
                            crate::kit::note(ui, status);
                        }
                        crate::kit::actions(ui, |ui| {
                            if crate::kit::primary(ui, "Save", true).clicked() {
                                choice = Some(Choice::Save);
                            }
                            if ui_kit::button(ui, DONT_SAVE, Button::Normal).clicked() {
                                choice = Some(Choice::Discard);
                            }
                            if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                choice = Some(Choice::Cancel);
                            }
                        });
                    });
                });
            match choice {
                Some(Choice::Save) => {
                    let next = self.controller.prompt.take();
                    self.save(false, next);
                }
                Some(Choice::Discard) => {
                    if let Some(next) = self.controller.prompt.take() {
                        self.proceed(next);
                    }
                }
                Some(Choice::Cancel) => {
                    if let Some(Transition::Open(Some(path))) = self.controller.prompt.take() {
                        self.last_open_outcome = Some(OpenPathOutcome::Canceled { path });
                    }
                    self.close_pending = false;
                }
                None => {}
            }
            return;
        }
        if !show_recovery_modal || self.recoveries.is_empty() {
            return;
        }
        self.recovery_selected = self.recovery_selected.min(self.recoveries.len() - 1);
        let Some(entry) = self.recoveries.get(self.recovery_selected).cloned() else {
            return;
        };
        let busy = self.busy();
        let mut choice = None;
        let mut discard_older = false;
        let mut confirm_discard_older = self.confirm_discard_older;
        let mut confirm_discard_recovery = self.confirm_discard_recovery;
        let mut selected = self.recovery_selected;
        let count = self.recoveries.len();
        let title = if count == 1 {
            "Recover an earlier session?".to_owned()
        } else {
            format!("Recover one of {count} earlier sessions?")
        };
        ui_kit::Window::new(egui::Id::unique("startup-recovery"), "status_warning", &title)
            .required()
            .show_body(ctx, |ui| {
                dialog_body(ui, |ui| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    // First, so a long list never pushes it out of reach.
                    if !self.older_recoveries.is_empty() {
                        crate::kit::status(
                            ui,
                            &older_sessions_note(self.older_recoveries.len()),
                            crate::kit::Tone::Dim,
                        );
                        ui.add_enabled_ui(!busy, |ui| {
                            crate::kit::actions(ui, |ui| {
                                if confirm_discard_older {
                                    if ui_kit::button(
                                        ui,
                                        "Confirm discard older",
                                        Button::DangerOutlined,
                                    )
                                    .clicked()
                                    {
                                        discard_older = true;
                                        confirm_discard_older = false;
                                    }
                                    if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                        confirm_discard_older = false;
                                    }
                                } else if ui_kit::button(ui, DISCARD_OLDER, Button::Normal)
                                    .clicked()
                                {
                                    confirm_discard_older = true;
                                }
                            });
                        });
                    }
                    let max_list_h = (ctx.content_rect().height() * 0.4).clamp(160.0, 320.0);
                    egui::ScrollArea::vertical()
                        .id_salt("startup-recovery-sessions")
                        .max_height(max_list_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (at, candidate) in self.recoveries.iter().enumerate() {
                                let mut on = at == selected;
                                let label = recovery_label(candidate, now);
                                if crate::kit::check_row(ui, &label, &mut on) && on {
                                    if selected != at {
                                        confirm_discard_recovery = false;
                                    }
                                    selected = at;
                                }
                            }
                        });
                    if let Some(path) = &entry.original_path {
                        crate::kit::value_row(ui, "File", &path.display().to_string());
                    }
                    if let Some(error) = &entry.error {
                        // The cause in plain words; the technical one on hover.
                        crate::kit::status(ui, UNREADABLE_NOTE, crate::kit::Tone::Error)
                            .on_hover_text(error);
                    }
                    crate::kit::note(
                        ui,
                        "Restore opens an unsaved copy of the checked session; once it is safe in this session, its old snapshot is removed. The original file is unchanged.",
                    );
                    ui.add_enabled_ui(!busy, |ui| {
                        crate::kit::actions(ui, |ui| {
                            if crate::kit::primary(ui, "Restore", entry.error.is_none()).clicked() {
                                confirm_discard_recovery = false;
                                choice = Some(Choice::Save);
                            }
                            if ui_kit::button(ui, "Keep for later", Button::Normal).clicked() {
                                confirm_discard_recovery = false;
                                confirm_discard_older = false;
                                choice = Some(Choice::Cancel);
                            }
                            if confirm_discard_recovery {
                                if ui_kit::button(ui, "Confirm discard", Button::DangerOutlined)
                                    .clicked()
                                {
                                    confirm_discard_recovery = false;
                                    choice = Some(Choice::Discard);
                                }
                                if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                    confirm_discard_recovery = false;
                                }
                            } else if ui_kit::button(ui, "Discard", Button::Normal).clicked() {
                                confirm_discard_recovery = true;
                            }
                        });
                    });
                });
            });
        self.recovery_selected = selected;
        self.confirm_discard_older = confirm_discard_older;
        self.confirm_discard_recovery = confirm_discard_recovery;
        if discard_older {
            self.recovery_choice_pending = true;
            self.send(Job::DiscardOlder(self.older_recoveries.clone()));
        }
        match choice {
            Some(Choice::Save) => {
                if let Some(ticket) = self.begin(Kind::Restore, None) {
                    self.recovery_choice_pending = true;
                    self.send(Job::Restore(ticket, entry.snapshot));
                }
            }
            Some(Choice::Cancel) => {
                // Kept on disk for the next launch; none is asked again now.
                self.recoveries.clear();
                self.older_recoveries.clear();
                self.recovery_selected = 0;
            }
            Some(Choice::Discard) => {
                self.recovery_choice_pending = true;
                self.send(Job::DiscardRecovery(entry.snapshot));
            }
            None => {}
        }
    }
}

/// The unsaved-changes answer that goes on without saving. It keeps no
/// recovery copy either: the session's snapshot is removed before the
/// window closes, as in Solidcraft.
const DONT_SAVE: &str = "Don't Save";
/// Why a run's new project was not made: the person kept theirs open.
const KEPT: &str = "The person kept their open project: they cancelled the question about its unsaved changes, so no new project was started and nothing changed.";

/// The recovery question's button that discards the sessions past the
/// listing's read limit.
const DISCARD_OLDER: &str = "Discard older sessions";

/// What the recovery question says about the sessions it did not read.
fn older_sessions_note(count: usize) -> String {
    let sessions = if count == 1 {
        "session is"
    } else {
        "sessions are"
    };
    format!(
        "{count} older {sessions} not listed: only the newest {} are read.",
        recovery::MAX_ENTRIES
    )
}

/// Why an unreadable recovery cannot be restored. Another version's
/// session is rejected, never migrated.
const UNREADABLE_NOTE: &str =
    "Saved by another version or damaged, so this session cannot be restored.";

fn format_utc_timestamp(unix_ms: u64) -> String {
    if unix_ms == 0 {
        return "unknown time".to_owned();
    }
    let total_secs = unix_ms / 1_000;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let days = i64::try_from(total_secs / 86_400).unwrap_or(0);
    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02} UTC")
}

fn recovery_age(saved_unix_ms: u64, now_ms: u64) -> String {
    let minutes = now_ms.saturating_sub(saved_unix_ms) / 60_000;
    match minutes {
        0 => "just now".to_owned(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        _ => format!(
            "{} ago",
            crate::kit::counted(
                usize::try_from(minutes / 1440).unwrap_or(usize::MAX),
                "day",
                "days"
            )
        ),
    }
}

/// One recovery as the dialog lists it: name, age and size (an unreadable
/// one: name and file age).
fn recovery_label(entry: &RecoveryEntry, now_ms: u64) -> String {
    let age = recovery_age(entry.saved_unix_ms, now_ms);
    if entry.error.is_some() {
        return format!("{} · {age}", entry.project_name);
    }
    let instances = match entry.instances {
        1 => "1 instance".to_owned(),
        n => format!("{n} instances"),
    };
    format!("{} · {age} · {instances}", entry.project_name)
}

#[derive(Clone, Copy)]
enum NotSavedChoice {
    Write(WriteProtected),
    SaveAs,
    Cancel,
}

#[derive(Clone, Copy)]
enum Choice {
    Save,
    Discard,
    Cancel,
}

/// Both documents share the same data: an undo or redo restored the very
/// snapshot that was saved.
/// Whether `a` and `b` are one state: the same shared sections.
fn same_document(a: &Document, b: &Document) -> bool {
    Arc::ptr_eq(&a.project, &b.project) && Arc::ptr_eq(&a.drafts, &b.drafts)
}

fn same_content(a: &Document, b: &Document) -> bool {
    Arc::ptr_eq(&a.project, &b.project) && Arc::ptr_eq(&a.drafts, &b.drafts)
}

/// Clear `project_id` across a loaded container and every board when opening
/// a file as an untitled copy (`Action::OpenCopy`) so the copy never inherits
/// the template's identity or assistant chat history and mints a fresh
/// `project_id` on its first save (`APP-01-b`).
fn clear_project_id_for_copy(multi: &mut MultiBoardFile) {
    multi.project_id = None;
    for board in multi.boards.values_mut() {
        board.project.production.project_id = None;
    }
}

/// The name the project panel proposes: the file's own, else the
/// project's name ("USB sensor board.sparksmith") without
/// characters a file name cannot hold, else [`sparksmith_core::UNTITLED`]
/// ("Untitled.sparksmith").
fn proposed_file_name(path: Option<&Path>, project: &str) -> String {
    if let Some(stem) = path.and_then(|p| p.file_stem()).and_then(|n| n.to_str()) {
        return format!("{stem}.{}", sparksmith_core::format::EXTENSION);
    }
    let stem: String = project
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | ':') && !c.is_control())
        .collect();
    let stem = match stem.trim().trim_start_matches('.') {
        "" => sparksmith_core::UNTITLED,
        stem => stem,
    };
    format!("{stem}.{}", sparksmith_core::format::EXTENSION)
}

/// Whether the engine's document differs from `saved` only by drafts that
/// hold nothing to publish (`drafts::unedited`): opened for editing and not
/// yet changed, or released again. Opening a component is not an edit.
fn only_unedited_drafts(saved: &Document, engine: &Engine) -> bool {
    use sparksmith_core::library::{Draft, Drafts, drafts::unedited};
    let now = engine.document();
    let (old, new) = (&saved.drafts, &now.drafts);
    if !Arc::ptr_eq(&saved.project, &now.project)
        || old.grid != new.grid
        || old.symbols != new.symbols
    {
        return false;
    }
    let work = |drafts: &'_ Drafts| -> Vec<Draft> {
        let idle = unedited(drafts, &now.project.library);
        let mut work = drafts.items.clone();
        work.retain(|d| !idle.contains(&d.id));
        work.sort_by_key(|d| d.id);
        work
    };
    work(old) == work(new)
}

/// The file a save panel gave, with its extension once. The panel proposes
/// a name with the rest selected but not the extension, so a typed
/// "board.sparksmith" becomes "board.sparksmith.sparksmith". A name that
/// exists either way is kept as given: the panel asked about that one only.
pub(crate) fn chosen(path: PathBuf) -> PathBuf {
    let once = path.with_extension("");
    let twice = match (path.extension(), once.extension()) {
        (Some(last), Some(before)) => last.eq_ignore_ascii_case(before),
        _ => false,
    };
    let taken = |path: &Path| path.symlink_metadata().is_ok();
    if twice && !taken(&path) && !taken(&once) {
        once
    } else {
        path
    }
}

/// A project saved under a plain name ("folder-copy") gets the project
/// extension appended, so Save as Folder and Save As accept the name a
/// person types (beta.2 QA S1-01). A name that already ends in it is kept;
/// so is one whose extended form exists, which the panel never asked about
/// replacing: the save then refuses the name instead of overwriting.
pub(crate) fn with_project_extension(path: PathBuf) -> PathBuf {
    if sparksmith_core::format::is_project_path(&path) || path.file_name().is_none() {
        return path;
    }
    let mut extended = path.clone().into_os_string();
    extended.push(".");
    extended.push(sparksmith_core::format::EXTENSION);
    let extended = PathBuf::from(extended);
    if extended.symlink_metadata().is_ok() {
        path
    } else {
        extended
    }
}

fn absolute_path(path: PathBuf) -> Outcome<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(path))
            .map_err(|e| e.to_string())
    }
}
/// The project a launch without a file and File › New open: empty, with
/// no parts, library or drafts, on the shipped new board and the fab profile
/// a new board takes (`sparksmith_io::new_project`): the user's default
/// (Settings), else the shipped one; with what to say when that default does
/// not read and the board starts on the shipped one. A missing or broken
/// shipped library is an error naming the file.
pub(crate) fn new_project() -> Result<(Engine, Option<String>), String> {
    // The app's context, current on the window's thread for the program's
    // life, is every engine's.
    let context =
        sparksmith_core::library::standards::Context::current().map_err(|e| e.to_string())?;
    sparksmith_io::new_project::engine_shown(&context).map_err(|e| e.to_string())
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(std::env::temp_dir)
}

/// Dialog content inset like the kit's cards, in the kit's form scope.
pub(crate) fn dialog_body(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let t = Tokens::get();
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(t.space_12 as i8, t.space_8 as i8))
        .show(ui, |ui| {
            ui.set_min_width(360.0);
            crate::kit::form(ui, add);
        });
}

#[cfg(test)]
#[path = "file_ui_tests.rs"]
mod quit_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Recoveries are told apart by age and size, not only by name.
    /// Some disk identity, for the controller's own bookkeeping.
    fn identity() -> DiskIdentity {
        DiskIdentity(sparksmith_core::ids::ContentHash([7; 32]))
    }

    #[test]
    fn recovery_rows_name_age_and_instances() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        RecoveryStore::new(dir.path())?.write(&Engine::demo()?.to_file(), None)?;
        let entry = RecoveryEntry {
            snapshot: recovery::list(dir.path())?
                .entries
                .pop()
                .ok_or("missing snapshot")?
                .snapshot,
            original_path: None,
            saved_unix_ms: 1_000_000,
            project_name: "Untitled".into(),
            instances: 4,
            error: None,
        };
        assert_eq!(
            recovery_label(&entry, 1_000_000 + 5 * 60_000),
            "Untitled · 5 min ago · 4 instances"
        );
        assert_eq!(
            recovery_label(&entry, 1_000_000 + 3 * 3_600_000),
            "Untitled · 3 h ago · 4 instances"
        );
        assert_eq!(
            recovery_label(&entry, 0),
            "Untitled · just now · 4 instances"
        );
        let unreadable = RecoveryEntry {
            project_name: recovery::UNREADABLE.into(),
            error: Some("unknown variant `x`".into()),
            ..entry
        };
        assert_eq!(
            recovery_label(&unreadable, 1_000_000 + 2 * 86_400_000),
            "Older or damaged recovery · 2 days ago"
        );
        Ok(())
    }

    /// Saving an untitled project proposes its name; a saved file keeps its
    /// own; once saved, the path (whose stem the title bar shows) is the
    /// chosen file.
    #[test]
    fn the_save_panel_proposes_the_project_name() -> Outcome<()> {
        assert_eq!(
            proposed_file_name(None, "USB sensor board"),
            "USB sensor board.sparksmith"
        );
        assert_eq!(proposed_file_name(None, " a/b:c "), "abc.sparksmith");
        assert_eq!(
            proposed_file_name(None, "  "),
            format!("{}.sparksmith", sparksmith_core::UNTITLED)
        );
        assert_eq!(
            proposed_file_name(Some(Path::new("/x/board.sparksmith")), "USB sensor board"),
            "board.sparksmith"
        );
        let mut controller = Controller::new(1);
        controller.observe(2);
        let ticket = controller.start(Kind::Save, None)?;
        let chosen = PathBuf::from("/x/USB sensor board.sparksmith");
        assert!(
            controller
                .saved(&ticket, chosen.clone(), identity())
                .is_some()
        );
        assert_eq!(controller.path.as_deref(), Some(chosen.as_path()));
        assert_eq!(
            chosen.file_stem().and_then(|s| s.to_str()),
            Some("USB sensor board")
        );
        Ok(())
    }

    #[test]
    fn a_save_marks_only_its_captured_revision_saved() -> Outcome<()> {
        let mut controller = Controller::new(1);
        assert!(!controller.dirty());
        controller.observe(2);
        assert!(controller.dirty());
        let ticket = controller.start(Kind::Save, None)?;
        controller.observe(3);
        let saved = controller.saved(&ticket, PathBuf::from("/tmp/x.sparksmith"), identity());
        assert_eq!(saved.map(|(current, _)| current), Some(false));
        assert!(controller.dirty(), "the newer edit stays unsaved");
        Ok(())
    }

    /// Fill copper the worker stores after opening is never saved, so it
    /// leaves nothing unsaved; on top of an edit, the edit stays unsaved.
    #[test]
    fn stored_fill_copper_leaves_nothing_unsaved() -> Outcome<()> {
        let showcase = Engine::showcase().map_err(|e| e.to_string())?;
        let tree =
            sparksmith_core::format::encode_tree(&showcase.to_file()).map_err(|e| e.to_string())?;
        let opened =
            sparksmith_core::format::decode_tree(&tree, sparksmith_core::format::LoadMode::Full)
                .map_err(|e| e.to_string())?;
        let mut engine = Engine::from_file(opened).map_err(|e| e.to_string())?;
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut files = FileUi::with_directory(
            &egui::Context::default(),
            rfd::AsyncFileDialog::new(),
            &engine,
            dir.path().to_path_buf(),
        );
        let before = engine.revision();
        assert!(engine.refill_stale().map_err(|e| e.to_string())? > 0);
        files.fills_stored(&engine, before);
        assert!(!files.controller.dirty());
        // An edit, then copper for it: the edit is still unsaved.
        let track = engine.project().tracks[0].id;
        engine
            .apply(
                engine.revision(),
                sparksmith_core::Operation::Layout(
                    sparksmith_core::layout::LayoutCommand::DeleteObjects {
                        objects: sparksmith_core::layout::several::Objects {
                            tracks: vec![track],
                            ..Default::default()
                        },
                    },
                ),
            )
            .map_err(|e| e.to_string())?;
        files.observe(&engine, 1.0);
        let before = engine.revision();
        engine.refill_stale().map_err(|e| e.to_string())?;
        files.fills_stored(&engine, before);
        assert!(files.controller.dirty());
        Ok(())
    }

    #[test]
    fn destructive_transitions_wait_for_a_choice_when_dirty() -> Outcome<()> {
        let mut controller = Controller::new(1);
        assert_eq!(controller.request(Transition::New), Some(Transition::New));
        controller.observe(2);
        assert_eq!(controller.request(Transition::Close), None);
        assert_eq!(controller.prompt, Some(Transition::Close));
        controller.adopt(5, None, None, false)?;
        assert!(!controller.dirty());
        assert!(controller.prompt.is_none());
        Ok(())
    }

    #[test]
    fn open_copy_clears_project_id_so_first_save_mints_fresh_identity() -> Outcome<()> {
        let mut file = Engine::demo().map_err(|e| e.to_string())?.to_file();
        let original_id = "11111111-1111-4111-8111-111111111111".to_owned();
        file.project.production.project_id = Some(original_id.clone());
        let mut multi = MultiBoardFile::from_editor_file(file).map_err(|e| e.to_string())?;
        assert_eq!(multi.project_id.as_deref(), Some(original_id.as_str()));

        clear_project_id_for_copy(&mut multi);
        assert!(multi.project_id.is_none());
        for board in multi.boards.values() {
            assert!(board.project.production.project_id.is_none());
        }

        let mut doc = multi
            .board(sparksmith_core::format::DEFAULT_BOARD_ID)
            .cloned()
            .ok_or_else(|| "missing default board".to_owned())?
            .into_document();
        let first = sparksmith_core::first_save(
            &mut doc,
            Path::new("copied-board.sparksmith"),
            "test-nonce-1",
        );
        assert!(!first.is_empty());
        assert!(doc.project.production.project_id.is_some());
        assert_ne!(
            doc.project.production.project_id.as_deref(),
            Some(original_id.as_str())
        );
        Ok(())
    }
}
