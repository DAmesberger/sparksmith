//! Library sources in the desktop (parts library S3): the configured local
//! library folders, their loaded catalogs, and the per-user favourites and
//! recents, persisted through `sparksmith_io::settings`.
//!
//! Folders are opened and indexed on a background thread; the UI only ever
//! sees finished results tagged with the scan that made them, so a slow
//! folder never freezes the editor and an older scan never replaces a newer
//! one. A source that cannot be searched stays listed with its reason.
//!
//! Document changes still go through the one engine: placing from a folder
//! is `library.place_from`, "Update project copy" is `library.import`
//! followed by the ordinary update review, promoting is
//! `library.promote_preview`, io's `write_bundle` and `library.promote`, and
//! duplicating is `library.duplicate`.
use crate::kit::{self, Tone};
use sparksmith_core::catalog::{
    CatalogContext, CatalogEntry, EntryKey, MAX_CONTEXT, SourceCatalog, UpdateAvailable,
};
use sparksmith_core::geometry::Point;
use sparksmith_core::ids::{LibraryId, SourceLineageId};
use sparksmith_core::library::Bundle;
use sparksmith_core::library::bundle::{Direction, SourceRevision};
use sparksmith_core::library::import::{
    MAX_FRESH_LINEAGES, OtherRevision, PlaceSource, PromotePlan,
};
use sparksmith_core::updates::Change;
use sparksmith_core::{
    ComponentRef, DefinitionId, Engine, LibraryCommand, Operation, Outcome, Query, QueryResult,
    Revision,
};
use sparksmith_io::library_folder::{self as folder, Disabled, Folder};
use sparksmith_io::library_folder_index::{self as index, IndexState};
use sparksmith_io::settings::{
    self, MAX_FAVOURITES, MAX_PANEL_WIDTH, MAX_RECENT, MAX_SOURCES, SourceSetting,
};
use sparksmith_io::settings::{UserDirs, UserSettings};
use sparksmith_ui::ui_kit::{self, Button};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

/// The conflict code `library.place_from` refuses a different project
/// revision of the same source lineage with (`OtherRevision::Refuse`).
pub const OTHER_REVISION: &str = "library.other_revision";

/// How one configured source stands.
#[derive(Clone, Debug)]
pub enum Status {
    /// A scan is reading it.
    Loading,
    /// Searchable: its manifest passed and its index loaded.
    Ready {
        folder: Folder,
        catalog: Arc<SourceCatalog>,
        index: IndexState,
    },
    /// Listed but not searchable, with the reason io gives.
    Disabled(Disabled),
    /// The manifest passed but the folder could not be indexed, or another
    /// configured folder already holds this library.
    Failed(String),
}

/// One configured source as the Browser and the sources card list it.
#[derive(Clone, Debug)]
pub struct SourceView {
    pub setting: SourceSetting,
    /// The manifest's name, else the one last seen (kept in settings),
    /// else the folder's file name.
    pub name: String,
    pub status: Status,
}

impl SourceView {
    fn pending(setting: SourceSetting) -> Self {
        Self {
            name: setting
                .name
                .clone()
                .unwrap_or_else(|| folder_name(&setting.path)),
            setting,
            status: Status::Loading,
        }
    }

    /// Why the source is not searchable; `None` while loading or ready.
    pub fn reason(&self) -> Option<String> {
        match &self.status {
            Status::Disabled(why) => Some(why.to_string()),
            Status::Failed(why) => Some(why.clone()),
            Status::Loading | Status::Ready { .. } => None,
        }
    }

    /// The Browser's dim trailing text: an entry count, "loading" or the
    /// reason it is disabled.
    pub fn secondary(&self) -> String {
        match &self.status {
            Status::Loading => "loading…".into(),
            Status::Ready { catalog, .. } => match catalog.entries.len() {
                1 => "1 entry".to_owned(),
                n => format!("{n} entries"),
            },
            _ => self.reason().unwrap_or_default(),
        }
    }

    /// Why the source cannot be searched, for its row of Library sources: a
    /// missing folder and one without its manifest read alike on disk, so
    /// the row names both and what to do.
    fn not_searchable(&self) -> String {
        match &self.status {
            Status::Disabled(Disabled::PathMissing) => format!(
                "Not searchable: the folder or its {} is missing; restore it or use Remove",
                sparksmith_io::library_folder::MANIFEST_FILE
            ),
            _ => format!("Not searchable: {}", self.secondary()),
        }
    }

    /// [`Self::secondary`] short enough for a Browser row; the full reason
    /// is the row's tip and the sources card's status.
    pub fn short(&self) -> String {
        match &self.status {
            Status::Disabled(Disabled::Malformed(_)) => "unreadable manifest".into(),
            Status::Failed(_) => "not searchable".into(),
            _ => self.secondary(),
        }
    }

    pub fn library(&self) -> Option<LibraryId> {
        match &self.status {
            Status::Ready { folder, .. } => Some(folder.manifest.library),
            _ => None,
        }
    }

    pub fn ready(&self) -> bool {
        matches!(self.status, Status::Ready { .. })
    }
}

fn folder_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

/// Open one configured folder and load its index: the reason it is
/// disabled is typed so the Browser can show it. Blocking; scans call it
/// off the UI thread.
pub fn load(setting: &SourceSetting, cache: Option<&Path>) -> SourceView {
    let mut view = SourceView::pending(setting.clone());
    view.status = match folder::inspect_folder(&setting.path) {
        Err(why) => Status::Disabled(why),
        Ok(opened) => {
            view.name = opened.manifest.name.clone();
            if !setting.enabled {
                Status::Disabled(Disabled::Off)
            } else {
                match cache {
                    None => Status::Failed("no user cache directory for the index".into()),
                    Some(cache) => match index::load_or_build(cache, &opened) {
                        Ok((catalog, state)) => Status::Ready {
                            folder: opened,
                            catalog: Arc::new(catalog),
                            index: state,
                        },
                        Err(error) => Status::Failed(format!("index failed: {error}")),
                    },
                }
            }
        }
    };
    view
}

/// A second configured folder holding a library already listed is not
/// searched: one library id, one catalog.
fn mark_duplicates(sources: &mut [SourceView]) {
    let mut seen: Vec<(LibraryId, String)> = Vec::new();
    for source in sources.iter_mut() {
        let Some(library) = source.library() else {
            continue;
        };
        if let Some((_, first)) = seen.iter().find(|(l, _)| *l == library) {
            source.status = Status::Failed(format!("same library as {first}"));
        } else {
            seen.push((library, source.setting.path.display().to_string()));
        }
    }
}

/// A folder entry chosen in the Place palette: a component, or a Part,
/// which `library.place_from` places as its component with the Part
/// assigned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderPick {
    pub library: LibraryId,
    pub lineage: SourceLineageId,
    pub revision: Revision,
    pub name: String,
}

impl FolderPick {
    /// The pick of a folder component or Part entry; `None` for a project
    /// entry or any other kind.
    pub fn of(entry: &CatalogEntry) -> Option<Self> {
        let EntryKey::Library { library, lineage } = entry.key() else {
            return None;
        };
        matches!(
            entry.kind,
            sparksmith_core::DefinitionKind::Component | sparksmith_core::DefinitionKind::Part
        )
        .then_some(())?;
        Some(Self {
            library,
            lineage,
            revision: entry.revision?,
            name: entry.name.clone(),
        })
    }
}

/// What placing from a folder did.
#[derive(Clone, Debug, PartialEq)]
pub enum Placed {
    Placed {
        designator: String,
        instance: sparksmith_core::Id,
        position: Point,
    },
    /// The project holds another revision of this source lineage: offer
    /// Keep both / Update project copy / Cancel.
    OtherRevision { message: String },
}

/// `library.place_from` of a bundle root at `position`, one undo step.
pub fn place(
    engine: &mut Engine,
    bundle: Bundle,
    position: Point,
    other_revision: OtherRevision,
) -> Result<Placed, String> {
    let source = PlaceSource::Bundle {
        bundle: Box::new(bundle),
    };
    place_source(engine, source, position, other_revision)
}

/// `library.place_from` of a component revision the project holds (the
/// catalog's Place in schematic), one undo step.
pub fn place_project(
    engine: &mut Engine,
    component: ComponentRef,
    position: Point,
) -> Result<Placed, String> {
    let source = PlaceSource::Project { component };
    place_source(engine, source, position, OtherRevision::default())
}

fn place_source(
    engine: &mut Engine,
    source: PlaceSource,
    position: Point,
    other_revision: OtherRevision,
) -> Result<Placed, String> {
    let operation = Operation::Library(LibraryCommand::PlaceFrom {
        source,
        position: sparksmith_core::units::PointNm::from_mm_f64_rounded(position)
            .map_err(|e| e.to_string())?,
        designator: None,
        other_revision,
    });
    match apply(engine, operation) {
        Ok(Outcome::PlacedFrom {
            designator,
            instance,
            ..
        }) => Ok(Placed::Placed {
            designator,
            instance,
            position,
        }),
        Ok(_) => Err("library.place_from returned an unexpected outcome".into()),
        Err(error) if is_other_revision(&error) => Ok(Placed::OtherRevision {
            message: choice_text(&error.to_string()),
        }),
        Err(error) => Err(error.to_string()),
    }
}

/// The refusal as the palette shows it: the code is for programs, the
/// sentence for people.
fn choice_text(message: &str) -> String {
    message
        .strip_prefix(OTHER_REVISION)
        .map(|rest| rest.trim_start_matches(':').trim_start())
        .unwrap_or(message)
        .to_owned()
}

/// `library.place_from`'s refusal of another project revision.
pub fn is_other_revision(error: &sparksmith_core::Error) -> bool {
    matches!(error, sparksmith_core::Error::Conflict(message) if message.contains(OTHER_REVISION))
}

/// What "Update project copy" did before its review opens.
#[derive(Clone, Debug)]
pub struct UpdateImport {
    /// The instances on another revision of the imported lineage and the
    /// imported revision; `None` when no instance needs moving.
    pub change: Option<Change>,
    /// The imported revision.
    pub target: ComponentRef,
    /// The engine revision right after the import, when it copied anything
    /// in: cancelling the review undoes exactly that step.
    pub imported: Option<u64>,
}

/// "Update project copy": `library.import` of the bundle (one undo step,
/// none when the project already holds it), then the update review of the
/// instances on another revision of the imported lineage (`only` narrows
/// them, as an instance's own Update… does). The review lists every
/// instance with a checkbox.
pub fn import_for_update(
    engine: &mut Engine,
    bundle: Bundle,
    only: Option<&[sparksmith_core::Id]>,
) -> Result<UpdateImport, String> {
    let before = engine.revision();
    let operation = Operation::Library(LibraryCommand::Import {
        bundle: Box::new(bundle),
    });
    let report = match apply(engine, operation) {
        Ok(Outcome::Imported { report }) => report,
        Ok(_) => return Err("library.import returned an unexpected outcome".into()),
        Err(error) => return Err(error.to_string()),
    };
    let target = ComponentRef::new(report.root.id, report.root.revision);
    let instances: Vec<_> = engine
        .project()
        .instances
        .iter()
        .filter(|i| i.component.id == target.id && i.component.revision != target.revision)
        .filter(|i| only.is_none_or(|only| only.contains(&i.id)))
        .map(|i| i.id)
        .collect();
    Ok(UpdateImport {
        change: (!instances.is_empty()).then(|| Change::ComponentRevision {
            instances,
            target,
            resolutions: Default::default(),
        }),
        target,
        imported: (engine.revision() != before).then(|| engine.revision()),
    })
}

/// Choose part on a folder Part: `library.import` of its bundle and
/// `instance.assign_part` on `instances`, as one undo step. A Part whose
/// generic part the project already made pins that placed part (the import
/// maps the folder's copy onto it); any refusal changes nothing. Returns
/// the Part's MPN.
pub fn assign_from(
    engine: &mut Engine,
    bundle: Bundle,
    instances: Vec<sparksmith_core::Id>,
) -> Result<String, String> {
    // The project copy the import makes, found on a copy of the project
    // the same way the command finds it, so both steps go in one batch.
    let mut project = engine.project().clone();
    let mut library = std::mem::take(&mut project.library);
    let mut allocate = || project.allocate().map(DefinitionId);
    let report = sparksmith_core::library::import::import(&mut library, &bundle, &mut allocate)
        .map_err(|e| e.to_string())?;
    let part = sparksmith_core::PartRef::new(report.root.id, report.root.revision);
    let mpn = library
        .part(part)
        .map(|p| p.definition.mpn.clone())
        .ok_or("the bundle's root is not a manufacturer part")?;
    let operations = vec![
        Operation::Library(LibraryCommand::Import {
            bundle: Box::new(bundle),
        }),
        crate::resolve_parts::assign(instances, Some(part)),
    ];
    engine
        .apply_all_hosted(
            engine.revision(),
            operations,
            sparksmith_core::Evaluators {
                footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
                board: None,
            },
        )
        .map_err(|e| e.to_string())?;
    Ok(mpn)
}

/// `library.duplicate` of a component revision into new draft lineages;
/// returns the new component lineage.
pub fn duplicate(
    engine: &mut Engine,
    component: ComponentRef,
    name: &str,
) -> Result<DefinitionId, String> {
    let operation = Operation::Library(LibraryCommand::Duplicate {
        component,
        name: name.to_owned(),
    });
    match apply(engine, operation) {
        Ok(Outcome::Duplicated { lineages }) => lineages
            .first()
            .copied()
            .ok_or_else(|| "library.duplicate made no lineage".into()),
        Ok(_) => Err("library.duplicate returned an unexpected outcome".into()),
        Err(error) => Err(error.to_string()),
    }
}

fn apply(engine: &mut Engine, operation: Operation) -> sparksmith_core::Result<Outcome> {
    engine.apply_with(
        engine.revision(),
        operation,
        &sparksmith_solidcraft::footprint::SketchEvaluator,
    )
}

/// The default name of a duplicate.
pub fn duplicate_name(name: &str) -> String {
    format!("{name} copy")
}

/// What the Component workspace asked for (its Library section).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComponentAction {
    Promote {
        component: ComponentRef,
        name: String,
    },
    Duplicate {
        component: ComponentRef,
        name: String,
    },
}

fn action_slot() -> egui::Id {
    egui::Id::unique("library-sources-component-action")
}

/// The Component workspace's Library section for the published revision
/// being authored: where it came from, and Promote to library… and
/// Duplicate. A choice is left for the app (see [`take_component_action`]),
/// which owns the engine and the sources.
pub fn component_section(ui: &mut egui::Ui, engine: &Engine, component: ComponentRef, name: &str) {
    let library = &engine.project().library;
    let origin = library
        .origins
        .iter()
        .filter(|o| o.local.id == component.id)
        .max_by_key(|o| o.local.revision);
    let names: Vec<(LibraryId, String)> = ui
        .ctx()
        .data(|d| d.get_temp(egui::Id::unique(SOURCE_NAMES)))
        .unwrap_or_default();
    let mut action = None;
    kit::section(ui, "library-source", "Library", true, None, |ui| {
        match origin {
            Some(record) => {
                let source = names
                    .iter()
                    .find(|(l, _)| *l == record.origin.library)
                    .map_or_else(|| record.origin.library.to_string(), |(_, n)| n.clone());
                match record.direction {
                    Direction::Promoted => {
                        kit::value_row(ui, "Source", "This project");
                        kit::value_row(
                            ui,
                            "Published",
                            &format!(
                                "{} to {source} as {}",
                                record.local.revision, record.origin.revision
                            ),
                        );
                    }
                    Direction::Imported => {
                        kit::value_row(ui, "Source", &source);
                        let text = if record.origin.revision == record.local.revision {
                            format!("{source} {}", record.origin.revision)
                        } else {
                            format!(
                                "{source} {} (project {})",
                                record.origin.revision, record.local.revision
                            )
                        };
                        kit::value_row(ui, "Copied from", &text);
                    }
                }
            }
            None => kit::value_row(ui, "Source", "This project"),
        }
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "Promote to library…", Button::Normal)
                .on_hover_text("Write this revision and what it needs to a library folder")
                .clicked()
            {
                action = Some(ComponentAction::Promote {
                    component,
                    name: name.to_owned(),
                });
            }
            if ui_kit::button(ui, "Duplicate", Button::Normal)
                .on_hover_text("Copy this component, its symbols and bindings into new drafts")
                .clicked()
            {
                action = Some(ComponentAction::Duplicate {
                    component,
                    name: duplicate_name(name),
                });
            }
        });
    });
    if let Some(action) = action {
        ui.ctx().data_mut(|d| d.insert_temp(action_slot(), action));
    }
}

/// The Component workspace's last Library action, once.
pub fn take_component_action(ctx: &egui::Context) -> Option<ComponentAction> {
    ctx.data_mut(|d| {
        let action = d.get_temp::<ComponentAction>(action_slot());
        d.remove::<ComponentAction>(action_slot());
        action
    })
}

/// Source names published for the Component workspace's Library section.
const SOURCE_NAMES: &str = "library-sources-names";

/// One finished scan.
struct Scan {
    ticket: u64,
    sources: Vec<SourceView>,
}

/// A finished promote write.
struct Written {
    ticket: u64,
    result: Result<usize, String>,
}

/// A folder picked in the sources card: added as is, or made a new empty
/// library first (on the picker's thread).
enum Picked {
    Cancelled,
    Add(PathBuf),
    Failed(String),
}

/// What a bundle read is for.
#[derive(Clone, Debug, PartialEq)]
pub enum BundlePurpose {
    /// `library.place_from` with this policy.
    Place(OtherRevision),
    /// "Update project copy", for these instances only when given.
    Update(Option<Vec<sparksmith_core::Id>>),
    /// Choose part: import the folder Part and assign it to these
    /// instances.
    Assign(Vec<sparksmith_core::Id>),
}

/// A finished bundle read.
pub struct ReadBundle {
    pub version: crate::document_version::DocumentVersion,
    pub pick: FolderPick,
    pub purpose: BundlePurpose,
    pub result: Result<Bundle, String>,
}

enum Event {
    Bundle(Box<ReadBundle>),
    Scan(Scan),
    Written(Written),
    Picked(Picked),
    /// The settings writer finished the save with this sequence number.
    Saved(u64, Result<(), String>),
    /// Background auto-provisioning of `"My Local Library"` finished.
    DefaultLocalReady(Result<PathBuf, String>),
    /// Background auto-promotion of a published part finished.
    AutoPromoted(bool),
}

/// The open Promote to library… card.
struct Promote {
    component: ComponentRef,
    name: String,
    target: Option<LibraryId>,
    /// Lineage ids drawn once for this card, so the preview and the
    /// recorded promote use the same ones.
    fresh: Vec<SourceLineageId>,
    /// Plan at (document revision, target).
    plan: Option<(u64, LibraryId, Result<PromotePlan, String>)>,
    /// A write is in flight with this ticket.
    writing: Option<u64>,
    error: Option<String>,
}

/// Notices for the app's status chip.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub text: String,
    pub error: bool,
}

pub struct LibrarySources {
    dirs: Option<UserDirs>,
    settings: UserSettings,
    /// Why settings or user directories are unavailable.
    problem: Option<String>,
    /// The settings file exists but could not be read: this session runs
    /// on defaults and never saves over that file.
    unreadable: bool,
    sources: Vec<SourceView>,
    /// Bumped whenever `context()` would return something else.
    generation: u64,
    /// The latest scan's ticket; older scans are dropped.
    scan: u64,
    /// Promote writes' tickets, apart from scans.
    writes: u64,
    /// Settings saves sent to the writer thread, and the last it reported.
    saves: (u64, u64),
    saver: Option<Sender<(u64, UserSettings)>>,
    sender: Sender<Event>,
    receiver: Receiver<Event>,
    repaint: Option<egui::Context>,
    card: bool,
    picking: bool,
    promote: Option<Promote>,
    /// A promote write finished with this many new files; its origins are
    /// recorded on the next `tick`.
    finished: Option<usize>,
    notices: Vec<Notice>,
    /// Favourites and recents of project-only entries: their lineage ids
    /// name something else in every other project, so they are kept for
    /// the open project only, never in the per-user settings.
    session_favourites: Vec<EntryKey>,
    session_recent: Vec<EntryKey>,
    /// Finished bundle reads.
    bundles: Vec<ReadBundle>,
    /// `library.updates_available` at (project, document revision, generation).
    updates: Option<(usize, u64, u64, Arc<Vec<UpdateAvailable>>)>,
    /// The turned-on online registry (Settings › Libraries), if any.
    online: Option<crate::online_library::OnlineLibrary>,
    /// How long its requests may hear nothing.
    network: sparksmith_assist::settings::Network,
    /// Why the configured registry could not start.
    online_problem: Option<String>,
    /// Bumped whenever the registry starts or stops.
    online_generation: u64,
    /// The generation sessions were last given.
    online_installed: u64,
    /// Palette searches the registry answered since the last take.
    online_searches: Vec<crate::online_library::OnlineSearch>,
    /// Resolved path of the auto-provisioned `"My Local Library"` folder.
    default_local_dir: Option<PathBuf>,
    /// True while background provisioning of `"My Local Library"` is in flight.
    provisioning_default: bool,
}

impl LibrarySources {
    /// Sources from the user's settings (`UserDirs::from_env`), scanned in
    /// the background.
    pub fn from_env(ctx: &egui::Context) -> Self {
        let mut sources = match UserDirs::from_env() {
            Ok(dirs) => Self::new(Some(dirs)),
            Err(error) => {
                let mut sources = Self::new(None);
                let problem = format!(
                    "Settings unavailable: {error}. {product} runs on default settings; \
                     changes made now are lost when it quits.",
                    product = sparksmith_core::product::NAME
                );
                sources.say(problem.clone(), true);
                sources.problem = Some(problem);
                sources
            }
        };
        sources.repaint = Some(ctx.clone());
        sources.ensure_default_local_library();
        sources.rescan();
        let config = sources.dirs.as_ref().map(|d| d.config.clone());
        sources.set_network(config.as_deref());
        sources.start_online();
        sources
    }

    /// Lazily provision `<data_dir>/local-library` (`"My Local Library"`) on a
    /// background thread when no writable local folder is configured and the
    /// user has not explicitly removed it.
    pub fn ensure_default_local_library(&mut self) {
        let Some(dir) = self.dirs.as_ref().map(UserDirs::default_local_library_dir) else {
            return;
        };
        self.ensure_default_local_library_at(dir);
    }

    /// [`Self::ensure_default_local_library`] targeting an explicit path
    /// (deterministic in tests).
    pub fn ensure_default_local_library_at(&mut self, dir: PathBuf) {
        self.default_local_dir = Some(dir.clone());
        if self.unreadable
            || self.provisioning_default
            || self.settings.library.default_local_library_dismissed
            || self.settings.sources.iter().any(|s| s.writable)
            || self.has_source_path(&dir)
        {
            return;
        }
        self.provisioning_default = true;
        let sender = self.sender.clone();
        let repaint = self.repaint.clone();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let result = match folder::inspect_folder(&dir) {
                Ok(_) => Ok(std::fs::canonicalize(&dir).unwrap_or(dir)),
                Err(Disabled::PathMissing) => std::fs::create_dir_all(&dir)
                    .map_err(|e| e.to_string())
                    .and_then(|()| {
                        folder::create_folder(&dir, settings::DEFAULT_LOCAL_LIBRARY_NAME)
                            .map_err(|e| e.to_string())
                    })
                    .map(|_| std::fs::canonicalize(&dir).unwrap_or(dir)),
                Err(other) => Err(other.to_string()),
            };
            let _ = sender.send(Event::DefaultLocalReady(result));
            if let Some(ctx) = repaint {
                ctx.request_repaint();
            }
        }));
    }

    fn has_source_path(&self, path: &Path) -> bool {
        let canonical = std::fs::canonicalize(path).ok();
        self.settings
            .sources
            .iter()
            .any(|s| s.path == path || canonical.as_ref().is_some_and(|c| s.path == *c))
    }

    fn is_default_local_path(&self, path: &Path) -> bool {
        let target = self
            .default_local_dir
            .clone()
            .or_else(|| self.dirs.as_ref().map(UserDirs::default_local_library_dir));
        let Some(target) = target else {
            return false;
        };
        if path == target {
            return true;
        }
        let canon_path = std::fs::canonicalize(path).ok();
        let canon_target = std::fs::canonicalize(&target).ok();
        canon_path.is_some() && canon_path == canon_target
    }

    /// (Re)start the effective online registry (`SPARKSMITH_HUB_URL`, saved
    /// setting, or default `hub.sparksmith.io`); disabled or `SPARKSMITH_OFFLINE`
    /// stops it cleanly.
    pub fn start_online(&mut self) {
        self.online = None;
        self.online_problem = None;
        self.online_generation = self.online_generation.wrapping_add(1);
        if settings::is_offline_env() {
            return;
        }
        let setting = self.registry_setting();
        if !setting.enabled {
            return;
        }
        let cache = self.dirs.as_ref().map(|d| d.cache.clone());
        match crate::online_library::OnlineLibrary::start(
            &setting.url,
            cache.as_deref(),
            self.repaint.clone(),
            self.network,
        ) {
            Ok(online) => self.online = Some(online),
            Err(error) => self.online_problem = Some(error),
        }
    }

    /// How long the registry's requests may hear nothing, as the person
    /// keeps it in `config`, from now on.
    pub fn set_network(&mut self, config: Option<&Path>) {
        match sparksmith_assist::settings::network(config) {
            Ok(network) => self.network = network,
            Err(error) => {
                self.say(
                    format!("The network settings could not be read: {error}"),
                    true,
                );
            }
        }
        if let Some(online) = &self.online {
            online.client().set_network(self.network);
        }
    }

    /// The running online registry.
    pub fn online(&self) -> Option<&crate::online_library::OnlineLibrary> {
        self.online.as_ref()
    }

    /// Sign in to, or out of, the running registry.
    pub fn account_action(&mut self, action: &crate::online_library::AccountAction) {
        use crate::online_library::AccountAction as A;
        let Some(online) = &mut self.online else {
            return;
        };
        match action {
            A::SignIn => online.sign_in(),
            A::Cancel => online.cancel_sign_in(),
            A::StopSignOut => online.stop_sign_out(),
            A::ReadIndex => online.sync(),
            A::StopIndex => online.stop_sync(),
            A::SignOut => online.sign_out(),
            A::ReadMyParts => online.read_my_parts(),
            A::Part(_) => online.part_started(),
            A::OpenBrowser(_) | A::Copy(_) | A::Confirm(_) | A::CancelPart => {}
        }
    }

    /// Changes whenever the registry starts or stops.
    pub fn online_generation(&self) -> u64 {
        self.online_generation
    }

    /// Reads a palette row's bundle for its preview, off the UI thread: a
    /// shipped component, a ready folder's, else the registry's (checked
    /// and mirrored as for placing).
    pub fn bundle_loader(&self) -> crate::place_palette::BundleLoader {
        let folders: Vec<Folder> = self
            .sources
            .iter()
            .filter_map(|s| match &s.status {
                Status::Ready { folder, .. } => Some(folder.clone()),
                _ => None,
            })
            .collect();
        let online = self.online.as_ref().map(|o| o.client());
        Arc::new(move |pick: FolderPick| {
            let root = SourceRevision {
                lineage: pick.lineage,
                revision: pick.revision,
            };
            if let Some(bundle) = sparksmith_automation::part_files::builtin_parts()
                .ok()
                .and_then(|parts| parts.component(pick.library, root))
            {
                return Ok(Bundle::clone(bundle));
            }
            if let Some(folder) = folders.iter().find(|f| f.manifest.library == pick.library) {
                return folder::read_bundle(folder, root).map_err(|e| e.to_string());
            }
            match &online {
                Some(client) => client.bundle(pick.library, root),
                None => Err("That library source is not available any more".into()),
            }
        })
    }

    /// The registry sessions should search with `src:online`, when it
    /// started or stopped since the last call: `Some(None)` when stopped.
    pub fn take_online_change(
        &mut self,
    ) -> Option<Option<Arc<dyn sparksmith_automation::session::online::OnlineSource>>> {
        if self.online_installed == self.online_generation {
            return None;
        }
        self.online_installed = self.online_generation;
        Some(
            self.online.as_ref().map(|o| {
                o.client() as Arc<dyn sparksmith_automation::session::online::OnlineSource>
            }),
        )
    }

    /// Why the configured registry is not running.
    pub fn online_problem(&self) -> Option<&str> {
        self.online_problem.as_deref()
    }

    /// The registry Settings › Libraries shows: `SPARKSMITH_HUB_URL` override
    /// when set, else the configured one, else the default Hub enabled.
    pub fn registry_setting(&self) -> settings::RegistrySetting {
        settings::effective_registry_setting(&self.settings)
    }

    /// Local library preferences (auto-save designed parts, default library dismissal).
    pub fn library_settings(&self) -> settings::LibrarySettings {
        self.settings.library
    }

    /// Keep local library preferences per user and bump generation so mirrored
    /// assistant sessions pick up changes immediately.
    pub fn set_library_settings(&mut self, library: settings::LibrarySettings) {
        if library != self.settings.library {
            self.settings.library = library;
            self.changed();
        }
    }

    /// Background auto-promotion of published Part Editor / component revisions
    /// into `"My Local Library"` (reusing the exact same smart filter and
    /// deduplication logic as `Session::promote_to_default_local_library`).
    pub fn auto_promote_published(
        &mut self,
        engine: &Engine,
        revisions: &[sparksmith_core::ids::DefinitionRef],
    ) {
        if !self.settings.library.auto_save_designed_parts {
            return;
        }
        let target = self.sources.iter().find_map(|s| {
            if !s.setting.enabled || !s.setting.writable {
                return None;
            }
            match &s.status {
                Status::Ready {
                    folder, catalog, ..
                } if sparksmith_automation::session::sources::is_default_local_folder(folder) => {
                    Some((folder.clone(), Arc::clone(catalog)))
                }
                _ => None,
            }
        });
        let Some((folder, catalog)) = target else {
            return;
        };
        let mut bundles = Vec::new();
        for id in sparksmith_automation::session::auto_promote::ordered_roots(revisions) {
            if let Some(prepared) =
                sparksmith_automation::session::auto_promote::prepare_auto_promote(
                    engine,
                    id,
                    &folder,
                    catalog.as_ref(),
                )
            {
                bundles.push(prepared.plan.bundle);
                // Promote the top-most Part/Component closure once per publish batch.
                break;
            }
        }
        if bundles.is_empty() {
            return;
        }
        let sender = self.sender.clone();
        let repaint = self.repaint.clone();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let mut wrote_any = false;
            for bundle in bundles {
                if folder::write_bundle(&folder, &bundle).is_ok() {
                    wrote_any = true;
                }
            }
            let _ = sender.send(Event::AutoPromoted(wrote_any));
            if let Some(ctx) = repaint {
                ctx.request_repaint();
            }
        }));
    }

    /// Keep `url` as the registry and turn it on or off; it restarts when
    /// either changed. A URL the settings would refuse is refused here.
    pub fn set_registry(&mut self, url: &str, enabled: bool) -> Result<(), String> {
        let url = url.trim().trim_end_matches('/').to_owned();
        settings::check_registry_url(&url).map_err(|e| e.to_string())?;
        let next = settings::RegistrySetting { url, enabled };
        if self.settings.registries.first() == Some(&next) {
            return Ok(());
        }
        self.settings.registries = vec![next];
        self.persist();
        self.start_online();
        Ok(())
    }

    /// Ask the registry for a palette search.
    pub fn online_search(&self, generation: u64, text: &str) {
        if let Some(online) = &self.online {
            online.search(generation, text);
        }
    }

    /// Ask the registry for an AI natural-language palette search (`POST /v1/search/nl`).
    pub fn online_search_nl_async(&self, generation: u64, text: &str) {
        if let Some(online) = &self.online {
            online.search_nl_async(generation, text);
        }
    }

    /// Tier-2 natural-language search via `OnlineSource::search_nl`; returns
    /// `Ok(None)` cleanly when offline, disabled, or unsigned-in.
    #[allow(dead_code)]
    pub fn online_search_nl(
        &self,
        text: &str,
        limit: usize,
    ) -> Result<Option<sparksmith_automation::session::online::OnlineNlReport>, String> {
        let Some(online) = &self.online else {
            return Ok(None);
        };
        online.search_nl(text, limit)
    }

    /// Ensure the configured online registry (default `hub.sparksmith.io`) is
    /// enabled and running, e.g. when the user explicitly clicks Sign in.
    pub fn ensure_online_enabled(&mut self) -> Result<(), String> {
        let reg = self.registry_setting();
        if !reg.enabled {
            self.set_registry(&reg.url, true)?;
        }
        Ok(())
    }

    /// Refresh the signed-in account state in the background if the online
    /// registry is active.
    pub fn refresh_online_account(&self) {
        if let Some(online) = &self.online {
            online.refresh_account();
        }
    }

    /// Drop the palette's searches up to `generation` (it closed).
    pub fn online_cancel(&self, generation: u64) {
        if let Some(online) = &self.online {
            online.cancel(generation);
        }
    }

    /// Palette searches answered since the last call.
    pub fn take_online_searches(&mut self) -> Vec<crate::online_library::OnlineSearch> {
        std::mem::take(&mut self.online_searches)
    }

    /// Sources from `dirs` (or in-memory only), not yet scanned.
    pub fn new(dirs: Option<UserDirs>) -> Self {
        let (sender, receiver) = mpsc::channel();
        let mut problem = None;
        let settings = match &dirs {
            Some(dirs) => settings::read_settings(&dirs.settings_path()).unwrap_or_else(|error| {
                problem = Some(format!(
                    "Settings in {} could not be read: {error}. {product} runs on default \
                     settings and does not save over that file; changes made now are lost \
                     when it quits.",
                    dirs.settings_path().display(),
                    product = sparksmith_core::product::NAME
                ));
                UserSettings::default()
            }),
            None => UserSettings::default(),
        };
        let unreadable = problem.is_some();
        let notices = problem
            .iter()
            .map(|text| Notice {
                text: text.clone(),
                error: true,
            })
            .collect();
        Self {
            sources: settings
                .sources
                .iter()
                .cloned()
                .map(SourceView::pending)
                .collect(),
            dirs,
            settings,
            problem,
            unreadable,
            generation: 0,
            scan: 0,
            writes: 0,
            saves: (0, 0),
            saver: None,
            sender,
            receiver,
            repaint: None,
            card: false,
            picking: false,
            promote: None,
            finished: None,
            notices,
            session_favourites: Vec::new(),
            session_recent: Vec::new(),
            bundles: Vec::new(),
            updates: None,
            online: None,
            network: sparksmith_assist::settings::Network::NO_LIMITS,
            online_problem: None,
            online_generation: 0,
            online_installed: 0,
            online_searches: Vec::new(),
            default_local_dir: None,
            provisioning_default: false,
        }
    }

    pub fn sources(&self) -> &[SourceView] {
        &self.sources
    }

    /// Whether a library folder is still being read, so a search may not
    /// have every entry yet.
    pub fn loading(&self) -> bool {
        self.sources
            .iter()
            .any(|s| matches!(s.status, Status::Loading))
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The settings and directories, for the assistant session's mirror of
    /// the person's sources (`Sources::mirror`): this browser is the one
    /// writer of the settings.
    pub fn mirrored(&self) -> (Option<UserDirs>, UserSettings) {
        (self.dirs.clone(), self.settings.clone())
    }

    /// Keep the sources a run changed on that mirror (a folder it created
    /// or added, with the same folder calls as Create and Add): saved and
    /// read again here, as the person's own change is.
    pub fn adopt_sources(&mut self, sources: Vec<SourceSetting>) {
        if self.settings.sources == sources {
            return;
        }
        self.settings.sources = sources;
        self.persist();
        self.rescan();
    }

    #[cfg(test)]
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    pub fn open_card(&mut self) {
        self.card = true;
    }

    pub fn card_open(&self) -> bool {
        self.card
    }

    pub fn close_card(&mut self) {
        self.card = false;
    }

    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    fn say(&mut self, text: impl Into<String>, error: bool) {
        self.notices.push(Notice {
            text: text.into(),
            error,
        });
    }

    /// What searches use: favourites, recents and every ready catalog.
    /// Project-only marks of this session come first among the recents.
    pub fn context(&self) -> CatalogContext {
        let mut recent: Vec<EntryKey> = Vec::new();
        for key in self.session_recent.iter().chain(&self.settings.recent) {
            if !recent.contains(key) {
                recent.push(*key);
            }
        }
        recent.truncate(MAX_CONTEXT);
        CatalogContext {
            favourites: self
                .settings
                .favourites
                .iter()
                .chain(&self.session_favourites)
                .copied()
                .take(MAX_CONTEXT)
                .collect(),
            recent,
            sources: self
                .sources
                .iter()
                .filter_map(|s| match &s.status {
                    Status::Ready { catalog, .. } => Some(Arc::clone(catalog)),
                    _ => None,
                })
                .collect(),
        }
    }

    /// The Browser width the user last dragged, if any.
    pub fn browser_width(&self) -> Option<f32> {
        self.settings.browser_width
    }

    /// Remember the Browser width per user (at the end of a drag). A width
    /// the settings would refuse is not kept.
    pub fn set_browser_width(&mut self, width: f32) {
        let width = Some(width).filter(|w| w.is_finite() && *w > 0.0 && *w <= MAX_PANEL_WIDTH);
        if width.is_some() && width != self.settings.browser_width {
            self.settings.browser_width = width;
            self.persist();
        }
    }

    /// The main window as last left.
    pub fn window(&self) -> Option<settings::WindowState> {
        self.settings.window
    }

    /// Remember the main window's state per user. A state the settings
    /// would refuse is not kept.
    pub fn set_window(&mut self, window: settings::WindowState) {
        if window.check().is_ok() && Some(window) != self.settings.window {
            self.settings.window = Some(window);
            self.persist();
        }
    }

    /// The part files last opened in the part-file chooser, most recent
    /// first.
    pub fn recent_part_files(&self) -> &[std::path::PathBuf] {
        &self.settings.part_files
    }

    /// Keep the chooser's recent part files per user (bounded and checked
    /// by [`UserSettings::remember_part_file`]).
    pub fn set_recent_part_files(&mut self, recent: &[std::path::PathBuf]) {
        let mut kept = UserSettings::default();
        for path in recent.iter().rev() {
            kept.remember_part_file(path.clone());
        }
        if kept.part_files != self.settings.part_files {
            self.settings.part_files = kept.part_files;
            self.persist();
        }
    }

    /// The project files last opened or saved, most recent first (File ›
    /// Open Recent).
    pub fn recent_projects(&self) -> &[std::path::PathBuf] {
        &self.settings.projects
    }

    /// Put the project file `path` first among the recent projects, per
    /// user (bounded and checked by [`UserSettings::remember_project`]).
    pub fn remember_project(&mut self, path: &std::path::Path) {
        if self.settings.projects.first().map(|p| p.as_path()) != Some(path) {
            self.settings.remember_project(path.to_path_buf());
            self.persist();
        }
    }

    /// Drop `path` from the recent projects (a file that is gone), or every
    /// one with `None` (Clear Menu).
    pub fn forget_projects(&mut self, path: Option<&std::path::Path>) {
        let before = self.settings.projects.len();
        self.settings
            .projects
            .retain(|p| path.is_some_and(|path| p != path));
        if self.settings.projects.len() != before {
            self.persist();
        }
    }

    /// The user's keymap and key-reveal settings.
    pub fn keyboard(&self) -> &settings::KeyboardSettings {
        &self.settings.keyboard
    }

    /// Keep new keyboard settings per user; ones the settings would refuse
    /// are not kept and the reason is returned.
    pub fn set_keyboard(&mut self, keyboard: settings::KeyboardSettings) -> Result<(), String> {
        keyboard.check().map_err(|e| e.to_string())?;
        if keyboard != self.settings.keyboard {
            self.settings.keyboard = keyboard;
            self.persist();
        }
        Ok(())
    }

    /// The production folder last chosen for the project file `project`.
    pub fn production_folder(&self, project: &std::path::Path) -> Option<&std::path::Path> {
        self.settings.production_folder(project)
    }

    /// Keep `folder` as the production folder of the project file
    /// `project`, per user (bounded and checked by
    /// [`UserSettings::remember_production_folder`]).
    pub fn set_production_folder(&mut self, project: &std::path::Path, folder: std::path::PathBuf) {
        if self.settings.production_folder(project) != Some(folder.as_path()) {
            self.settings
                .remember_production_folder(project.to_path_buf(), folder);
            self.persist();
        }
    }

    /// The profile library id a new board starts with (Settings).
    pub fn default_rule_profile(&self) -> Option<String> {
        self.settings.default_rule_profile.clone()
    }

    /// Keep the default fab profile per user.
    pub fn set_default_rule_profile(&mut self, id: Option<String>) {
        if id != self.settings.default_rule_profile {
            self.settings.default_rule_profile = id;
            self.persist();
        }
    }

    /// The board selection filter as last set.
    pub fn selection_filter(&self) -> settings::SelectionFilter {
        self.settings.selection_filter
    }

    /// Keep the board selection filter per user.
    pub fn set_selection_filter(&mut self, filter: settings::SelectionFilter) {
        if filter != self.settings.selection_filter {
            self.settings.selection_filter = filter;
            self.persist();
        }
    }

    /// Row density, reduced motion and saved filters (Settings › Lists).
    pub fn list_settings(&self) -> &settings::ListSettings {
        &self.settings.lists
    }

    /// Keep the lists' settings per user; a change the settings refuse
    /// (past the saved-filter bound) is not kept.
    pub fn set_list_settings(&mut self, lists: settings::ListSettings) {
        if lists != self.settings.lists && lists.check().is_ok() {
            self.settings.lists = lists;
            self.persist();
        }
    }

    /// Interface preferences (Settings › Interface): theme and linked-design auto-reload.
    pub fn interface_settings(&self) -> settings::InterfaceSettings {
        self.settings.interface
    }

    /// Keep the interface preferences per user.
    pub fn set_interface_settings(&mut self, interface: settings::InterfaceSettings) {
        if interface != self.settings.interface {
            self.settings.interface = interface;
            self.persist();
        }
    }

    /// 3D studio viewport display preferences (Settings › Interface, 3D toolbar).
    pub fn viewport_3d_settings(&self) -> &settings::Viewport3dSettings {
        &self.settings.viewport_3d
    }

    /// Keep the 3D studio viewport display preferences per user; invalid slugs
    /// are not kept.
    pub fn set_viewport_3d_settings(&mut self, viewport_3d: settings::Viewport3dSettings) {
        if viewport_3d != self.settings.viewport_3d && viewport_3d.check().is_ok() {
            self.settings.viewport_3d = viewport_3d;
            self.persist();
        }
    }

    /// The impedance tolerance, percent, the checks use for a net class
    /// that states none (Settings): the user's own, else the shipped
    /// default; an error names the shipped file when it cannot be read.
    pub fn impedance_tolerance(&self) -> sparksmith_io::Result<f64> {
        Ok(self
            .settings
            .impedance_tolerance_or(&settings::SettingsDefaults::shipped()?))
    }

    /// Keep the impedance tolerance per user; a value out of bounds is
    /// not kept.
    pub fn set_impedance_tolerance(&mut self, pct: f64) {
        let mut next = self.settings.clone();
        next.impedance_tolerance = Some(pct);
        if next != self.settings && next.check().is_ok() {
            self.settings = next;
            self.persist();
        }
    }

    /// Set up `engine` from Settings as every host does
    /// ([`settings::UserSettings::configure`]): a waiver's required reason
    /// and what the checks take.
    pub fn configure(&self, engine: &mut sparksmith_core::Engine) -> sparksmith_io::Result<()> {
        self.settings
            .configure(engine, settings::SettingsDefaults::shipped)
    }

    /// Whether the app's waivers need a reason (Settings).
    pub fn require_waiver_reason(&self) -> bool {
        self.settings.require_waiver_reason
    }

    /// The update check's setting and bookkeeping (Settings › Updates).
    pub fn update_settings(&self) -> &settings::UpdateSettings {
        &self.settings.updates
    }

    /// Keep the update check's setting and bookkeeping per user.
    pub fn set_update_settings(&mut self, updates: settings::UpdateSettings) {
        if updates != self.settings.updates {
            self.settings.updates = updates;
            self.persist();
        }
    }

    /// The learned routing prior setting (Settings › Routing).
    pub fn routing_prior(&self) -> &settings::RoutingPriorSetting {
        &self.settings.routing_prior
    }

    /// Keep the learned routing prior setting per user.
    pub fn set_routing_prior(&mut self, prior: settings::RoutingPriorSetting) {
        if prior != self.settings.routing_prior {
            self.settings.routing_prior = prior;
            self.persist();
        }
    }

    /// Keep the waiver-reason setting per user.
    pub fn set_require_waiver_reason(&mut self, required: bool) {
        if required != self.settings.require_waiver_reason {
            self.settings.require_waiver_reason = required;
            self.persist();
        }
    }

    #[cfg(test)]
    pub fn is_favourite(&self, key: &EntryKey) -> bool {
        self.settings.favourites.contains(key)
    }

    /// Cmd+D in the palette: mark or unmark a favourite. A library key is
    /// persisted per user; a project-only key is kept for this project.
    pub fn toggle_favourite(&mut self, key: EntryKey) {
        let list = match key {
            EntryKey::Library { .. } => &mut self.settings.favourites,
            EntryKey::Project { .. } => &mut self.session_favourites,
        };
        if let Some(at) = list.iter().position(|k| *k == key) {
            list.remove(at);
        } else {
            list.insert(0, key);
            list.truncate(MAX_FAVOURITES);
        }
        self.marked(key);
    }

    /// A placed or picked entry, most recent first: persisted per user for
    /// a library key, kept for this project for a project-only key.
    pub fn used(&mut self, key: EntryKey) {
        let list = match key {
            EntryKey::Library { .. } => &mut self.settings.recent,
            EntryKey::Project { .. } => &mut self.session_recent,
        };
        list.retain(|k| *k != key);
        list.insert(0, key);
        list.truncate(MAX_RECENT);
        self.marked(key);
    }

    fn marked(&mut self, key: EntryKey) {
        match key {
            EntryKey::Library { .. } => self.changed(),
            EntryKey::Project { .. } => self.generation = self.generation.wrapping_add(1),
        }
    }

    /// Another document was opened: forget the project-only marks and an
    /// open Promote card, whose lineage ids meant something in the old
    /// project only.
    pub fn forget_project(&mut self) {
        self.promote = None;
        self.finished = None;
        if !self.session_favourites.is_empty() || !self.session_recent.is_empty() {
            self.session_favourites.clear();
            self.session_recent.clear();
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// `library.updates_available` against the ready sources, kept until
    /// the document or the sources change.
    pub fn updates(&mut self, engine: &Engine) -> Arc<Vec<UpdateAvailable>> {
        let key = (
            Arc::as_ptr(engine.project_arc()) as usize,
            engine.revision(),
            self.generation,
        );
        if let Some((p, r, g, updates)) = &self.updates
            && (*p, *r, *g) == key
        {
            return Arc::clone(updates);
        }
        let sources = self.context().sources;
        let updates = Arc::new(
            sparksmith_core::catalog::updates_available(&engine.project().library, &sources)
                .unwrap_or_default(),
        );
        self.updates = Some((key.0, key.1, key.2, Arc::clone(&updates)));
        updates
    }

    fn changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.persist();
    }

    /// Save the settings on the writer thread: one thread, so saves land in
    /// order, and a burst of changes writes only the newest. Settings read
    /// from an unreadable file are defaults, so they are never written over
    /// it; the problem shown at startup stays.
    fn persist(&mut self) {
        let Some(dirs) = &self.dirs else {
            return;
        };
        if self.unreadable {
            return;
        }
        let saver = self.saver.get_or_insert_with(|| {
            let (saver, saves) = mpsc::channel::<(u64, UserSettings)>();
            let path = dirs.settings_path();
            let events = self.sender.clone();
            std::thread::spawn(sparksmith_core::library::standards::carried(move || {
                while let Ok(mut save) = saves.recv() {
                    while let Ok(newer) = saves.try_recv() {
                        save = newer;
                    }
                    let result =
                        settings::write_settings(&path, &save.1).map_err(|e| e.to_string());
                    if events.send(Event::Saved(save.0, result)).is_err() {
                        break;
                    }
                }
            }));
            saver
        });
        self.saves.0 = self.saves.0.wrapping_add(1);
        if saver.send((self.saves.0, self.settings.clone())).is_err() {
            self.problem = Some("Library settings not saved: the writer stopped".into());
        }
    }

    fn saved(&mut self, sequence: u64, result: Result<(), String>) {
        self.saves.1 = sequence;
        match result {
            Ok(()) => self.problem = None,
            Err(error) => self.problem = Some(format!("Library settings not saved: {error}")),
        }
    }

    /// Add a folder as a source (enabled, writable) and rescan.
    pub fn add(&mut self, path: PathBuf) -> Result<(), String> {
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        if self.settings.sources.iter().any(|s| s.path == path) {
            return Err(format!("{} is already a library source", path.display()));
        }
        if self.settings.sources.len() >= MAX_SOURCES {
            return Err(format!("At most {MAX_SOURCES} library sources"));
        }
        if self.is_default_local_path(&path) {
            self.settings.library.default_local_library_dismissed = false;
        }
        self.settings.sources.push(SourceSetting {
            path,
            enabled: true,
            writable: true,
            name: None,
        });
        self.persist();
        self.rescan();
        Ok(())
    }

    pub fn remove(&mut self, at: usize) {
        if at < self.settings.sources.len() {
            let removed = self.settings.sources.remove(at);
            if self.is_default_local_path(&removed.path) {
                self.settings.library.default_local_library_dismissed = true;
            }
            self.persist();
            self.rescan();
        }
    }

    pub fn set_enabled(&mut self, at: usize, enabled: bool) {
        if let Some(source) = self.settings.sources.get_mut(at) {
            source.enabled = enabled;
            self.persist();
            self.rescan();
        }
    }

    pub fn set_writable(&mut self, at: usize, writable: bool) {
        if let Some(source) = self.settings.sources.get_mut(at) {
            source.writable = writable;
            if let Some(view) = self.sources.get_mut(at) {
                view.setting.writable = writable;
            }
            self.persist();
        }
    }

    /// Re-read every source in the background. Sources show "loading" until
    /// the scan reports; only the newest scan is kept.
    pub fn rescan(&mut self) {
        self.scan = self.scan.wrapping_add(1);
        let ticket = self.scan;
        let settings = self.settings.sources.clone();
        self.sources = settings.iter().cloned().map(SourceView::pending).collect();
        self.generation = self.generation.wrapping_add(1);
        let cache = self.dirs.as_ref().map(|d| d.cache.clone());
        let sender = self.sender.clone();
        let repaint = self.repaint.clone();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let mut sources: Vec<SourceView> = settings
                .iter()
                .map(|setting| load(setting, cache.as_deref()))
                .collect();
            mark_duplicates(&mut sources);
            let _ = sender.send(Event::Scan(Scan { ticket, sources }));
            if let Some(ctx) = repaint {
                ctx.request_repaint();
            }
        }));
    }

    /// Take finished background work. Returns whether anything changed.
    pub fn receive(&mut self) -> bool {
        let mut changed = false;
        while let Ok(event) = self.receiver.try_recv() {
            changed = true;
            self.handle(event);
        }
        if let Some(online) = &mut self.online {
            let (searches, bundles) = online.receive();
            changed |= !searches.is_empty() || !bundles.is_empty();
            self.online_searches.extend(searches);
            self.bundles.extend(bundles);
        }
        changed
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Scan(scan) if scan.ticket == self.scan => self.scanned(scan.sources),
            Event::Scan(_) => {}
            Event::Written(written) => self.written(written),
            Event::Bundle(read) => self.bundles.push(*read),
            Event::Picked(picked) => self.picked(picked),
            Event::Saved(sequence, result) => self.saved(sequence, result),
            Event::DefaultLocalReady(result) => self.default_local_ready(result),
            Event::AutoPromoted(wrote) => {
                if wrote {
                    self.rescan();
                }
            }
        }
    }

    fn default_local_ready(&mut self, result: Result<PathBuf, String>) {
        self.provisioning_default = false;
        let Ok(path) = result else {
            return;
        };
        if self.unreadable
            || self.settings.library.default_local_library_dismissed
            || self.settings.sources.iter().any(|s| s.writable)
            || self.has_source_path(&path)
            || self.settings.sources.len() >= MAX_SOURCES
        {
            return;
        }
        self.settings.sources.push(SourceSetting {
            path,
            enabled: true,
            writable: true,
            name: Some(settings::DEFAULT_LOCAL_LIBRARY_NAME.to_owned()),
        });
        self.persist();
        self.rescan();
    }

    /// Block until the current scan, default local provisioning, and every
    /// settings save reported.
    #[cfg(test)]
    pub fn wait(&mut self) -> Result<(), String> {
        while self.provisioning_default
            || self
                .sources
                .iter()
                .any(|s| matches!(s.status, Status::Loading))
            || self.saves.1 != self.saves.0
        {
            match self
                .receiver
                .recv_timeout(std::time::Duration::from_secs(20))
            {
                Ok(event) => self.handle(event),
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(())
    }

    /// A finished scan: keep each readable manifest's name in the settings,
    /// so a folder that goes missing is still listed as its library.
    fn scanned(&mut self, sources: Vec<SourceView>) {
        let mut renamed = false;
        for view in &sources {
            let Some(name) = (match &view.status {
                Status::Ready { folder, .. } => Some(folder.manifest.name.clone()),
                Status::Disabled(Disabled::Off) => Some(view.name.clone()),
                _ => None,
            }) else {
                continue;
            };
            if let Some(setting) = self
                .settings
                .sources
                .iter_mut()
                .find(|s| s.path == view.setting.path)
                && setting.name.as_deref() != Some(name.as_str())
            {
                setting.name = Some(name);
                renamed = true;
            }
        }
        self.sources = sources;
        self.generation = self.generation.wrapping_add(1);
        if renamed {
            self.persist();
        }
    }

    fn folder(&self, library: LibraryId) -> Result<&Folder, String> {
        self.sources
            .iter()
            .find_map(|s| match &s.status {
                Status::Ready { folder, .. } if folder.manifest.library == library => Some(folder),
                _ => None,
            })
            .ok_or_else(|| "That library source is not available any more".into())
    }

    /// Read the bundle of a folder entry (its revision and closure) on a
    /// worker: `read_bundle` reads only the closure's files, but that is
    /// still file I/O, kept off the UI thread. The result comes back from
    /// [`Self::take_bundles`] tagged with `purpose`.
    pub fn read_bundle(&mut self, engine: &Engine, pick: FolderPick, purpose: BundlePurpose) {
        let version = crate::document_version::DocumentVersion::of(engine);
        // A shipped component (the palette's shipped parts): read with
        // the shipped library, so it is here already.
        let root = SourceRevision {
            lineage: pick.lineage,
            revision: pick.revision,
        };
        if let Some(bundle) = sparksmith_automation::part_files::builtin_parts()
            .ok()
            .and_then(|parts| parts.component(pick.library, root))
        {
            self.bundles.push(ReadBundle {
                version,
                pick,
                purpose,
                result: Ok(Bundle::clone(bundle)),
            });
            return;
        }
        // Not a folder's: an online registry's root, fetched and checked
        // on the registry's worker.
        if self.folder(pick.library).is_err()
            && let Some(online) = &mut self.online
        {
            online.bundle(pick, purpose, version);
            return;
        }
        let folder = match self.folder(pick.library) {
            Ok(folder) => folder.clone(),
            Err(error) => {
                self.bundles.push(ReadBundle {
                    version,
                    pick,
                    purpose,
                    result: Err(error),
                });
                return;
            }
        };
        let sender = self.sender.clone();
        let repaint = self.repaint.clone();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let result = folder::read_bundle(
                &folder,
                SourceRevision {
                    lineage: pick.lineage,
                    revision: pick.revision,
                },
            )
            .map_err(|e| format!("Reading {} failed: {e}", pick.name));
            let _ = sender.send(Event::Bundle(Box::new(ReadBundle {
                version,
                pick,
                purpose,
                result,
            })));
            if let Some(ctx) = repaint {
                ctx.request_repaint();
            }
        }));
    }

    /// Bundles read since the last call, in the order they finished.
    pub fn take_bundles(&mut self) -> Vec<ReadBundle> {
        std::mem::take(&mut self.bundles)
    }

    /// Wait for a completed folder read without applying it to the document.
    #[cfg(test)]
    pub fn wait_for_bundle(&mut self) -> Result<(), String> {
        while self.bundles.is_empty() {
            let event = self
                .receiver
                .recv_timeout(std::time::Duration::from_secs(20))
                .map_err(|e| e.to_string())?;
            self.handle(event);
        }
        self.bundles[0]
            .result
            .as_ref()
            .map(|_| ())
            .map_err(Clone::clone)
    }

    /// Ready sources `library.promote` may write to.
    fn writable(&self) -> Vec<(LibraryId, String)> {
        self.sources
            .iter()
            .filter(|s| s.setting.writable)
            .filter_map(|s| s.library().map(|l| (l, s.name.clone())))
            .collect()
    }

    /// Open the Promote to library… card for a component revision.
    pub fn begin_promote(&mut self, component: ComponentRef, name: String) {
        let fresh = (0..MAX_FRESH_LINEAGES)
            .map(|_| folder::new_lineage_id())
            .collect::<Result<Vec<_>, _>>();
        let (fresh, error) = match fresh {
            Ok(fresh) => (fresh, None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        self.promote = Some(Promote {
            component,
            name,
            target: self.writable().first().map(|(l, _)| *l),
            fresh,
            plan: None,
            writing: None,
            error,
        });
    }

    /// `library.promote_preview` for the open card, recomputed when the
    /// document or the target changed.
    fn refresh_plan(&mut self, engine: &Engine) {
        let names = self.writable();
        let Some(promote) = &mut self.promote else {
            return;
        };
        let Some(target) = promote.target else {
            promote.plan = None;
            return;
        };
        let fresh = promote
            .plan
            .as_ref()
            .is_some_and(|(r, l, _)| *r == engine.revision() && *l == target);
        if fresh || promote.writing.is_some() {
            return;
        }
        let name = names
            .iter()
            .find(|(l, _)| *l == target)
            .map_or_else(String::new, |(_, n)| n.clone());
        let plan = match engine.query(Query::PromotePreview {
            root: promote.component.erased(),
            library: target,
            name,
            fresh: promote.fresh.clone(),
        }) {
            Ok(QueryResult::Promote(plan)) => Ok(*plan),
            Ok(_) => Err("unexpected report".into()),
            Err(error) => Err(error.to_string()),
        };
        promote.plan = Some((engine.revision(), target, plan));
    }

    /// Write the previewed bundle to the folder in the background; the
    /// origins are recorded once the write reports.
    fn start_write(&mut self) {
        let Some(promote) = &self.promote else {
            return;
        };
        let Some((_, library, Ok(plan))) = &promote.plan else {
            return;
        };
        let folder = match self.folder(*library) {
            Ok(folder) => folder.clone(),
            Err(error) => {
                if let Some(promote) = &mut self.promote {
                    promote.error = Some(error);
                }
                return;
            }
        };
        let bundle = plan.bundle.clone();
        self.writes = self.writes.wrapping_add(1);
        let ticket = self.writes;
        let sender = self.sender.clone();
        let repaint = self.repaint.clone();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let result = folder::write_bundle(&folder, &bundle)
                .map(|report| report.written.len())
                .map_err(|e| e.to_string());
            let _ = sender.send(Event::Written(Written { ticket, result }));
            if let Some(ctx) = repaint {
                ctx.request_repaint();
            }
        }));
        if let Some(promote) = &mut self.promote {
            promote.writing = Some(ticket);
            promote.error = None;
        }
    }

    fn written(&mut self, written: Written) {
        let Some(promote) = &mut self.promote else {
            return;
        };
        if promote.writing != Some(written.ticket) {
            return;
        }
        match written.result {
            Ok(count) => {
                // Recorded by `finish_promote` with the engine.
                promote.writing = None;
                promote.error = None;
                self.finished = Some(count);
            }
            Err(error) => {
                promote.writing = None;
                promote.error = Some(format!("Writing the library failed: {error}"));
            }
        }
    }
}

/// What one sources-card frame asked for.
enum CardAction {
    Remove(usize),
    Enabled(usize, bool),
    Writable(usize, bool),
    Add,
    Create,
    Rescan,
    Reveal(PathBuf),
}

/// The file manager's name for revealing a folder.
pub(crate) const REVEAL: &str = if cfg!(target_os = "macos") {
    "Show in Finder"
} else {
    "Show folder"
};

/// Show a folder in the system file manager, without waiting for it.
pub(crate) fn reveal(path: &Path) {
    let mut command = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        command.arg("-R");
        command
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("explorer")
    } else {
        std::process::Command::new("xdg-open")
    };
    // Spawned, never waited on: a slow file manager cannot block the UI.
    let _ = command.arg(path).spawn();
}

/// A dim layer under a card that blocks the canvas and cards beneath it;
/// a click on it closes the card. The card is kept above it.
fn scrim(ctx: &egui::Context, card: egui::Id) -> bool {
    let t = sparksmith_ui::theme::Tokens::get();
    let id = card.with("scrim");
    let rect = ctx.content_rect();
    let clicked = ui_kit::Container::new(ctx, ui_kit::Surface::InputShield)
        .area(id)
        .order(egui::Order::Middle)
        .fixed_pos(rect.min)
        .movable(false)
        .show(ctx, |ui| {
            let (r, response) = ui.allocate_exact_size(rect.size(), egui::Sense::click());
            ui.painter()
                .rect_filled(r, 0.0, t.figure_shadow.gamma_multiply(0.55));
            response.clicked()
        })
        .inner;
    ctx.move_to_top(egui::LayerId::new(egui::Order::Middle, id));
    ctx.move_to_top(egui::LayerId::new(egui::Order::Middle, card));
    clicked
}

impl LibrarySources {
    fn picked(&mut self, picked: Picked) {
        self.picking = false;
        match picked {
            Picked::Cancelled => {}
            Picked::Add(path) => {
                if let Err(error) = self.add(path) {
                    self.say(error, true);
                }
            }
            Picked::Failed(error) => self.say(error, true),
        }
    }

    /// Pick a folder without blocking the UI: the native dialog's future is
    /// made here, on the event thread, and awaited on a worker, as the file
    /// workflow does. `create` makes it an empty library first.
    fn pick(&mut self, create: bool) {
        if self.picking {
            return;
        }
        let dialog = crate::file_picker::dialog_opt(self.repaint.as_ref()).set_title(if create {
            "Choose an empty folder for the new library"
        } else {
            "Add a library folder"
        });
        let sender = self.sender.clone();
        if crate::file_picker::spawn_dialog_callback(
            self.repaint.clone(),
            dialog,
            crate::file_picker::DialogKind::PickFolder,
            "sparksmith-library-folder",
            move |picked| {
                let picked = match picked {
                    None => Picked::Cancelled,
                    Some(path) if create => match folder::create_folder(&path, &folder_name(&path))
                    {
                        Ok(_) => Picked::Add(path),
                        Err(error) => Picked::Failed(format!(
                            "Creating a library in {} failed: {error}",
                            path.display()
                        )),
                    },
                    Some(path) => Picked::Add(path),
                };
                let _ = sender.send(Event::Picked(picked));
            },
        )
        .is_ok()
        {
            self.picking = true;
        }
    }

    /// Per frame: take background results, keep the promote preview current
    /// and record a finished promote's origins (`library.promote`, one undo
    /// step, at the revision it was previewed at).
    pub fn tick(&mut self, ctx: &egui::Context, engine: &mut Engine, busy: bool) {
        self.receive();
        let names: Vec<(LibraryId, String)> = self
            .sources
            .iter()
            .filter_map(|s| s.library().map(|l| (l, s.name.clone())))
            .collect();
        ctx.data_mut(|d| d.insert_temp(egui::Id::unique(SOURCE_NAMES), names));
        // A file operation in flight owns the document; record afterwards.
        if !busy && self.finished.take().is_some() {
            self.finish_promote(engine);
        }
        self.refresh_plan(engine);
    }

    fn finish_promote(&mut self, engine: &mut Engine) {
        let Some(promote) = &self.promote else {
            return;
        };
        let Some((revision, library, Ok(plan))) = &promote.plan else {
            return;
        };
        let operation = Operation::Library(LibraryCommand::Promote {
            root: promote.component.erased(),
            library: *library,
            name: plan.bundle.name.clone(),
            fresh: promote.fresh.clone(),
        });
        let source = plan.bundle.name.clone();
        let records = plan.bundle.records.len();
        match engine.apply_with(
            *revision,
            operation,
            &sparksmith_solidcraft::footprint::SketchEvaluator,
        ) {
            Ok(_) => {
                self.say(
                    format!(
                        "Promoted {} to {source} ({records} revision{})",
                        promote.name,
                        if records == 1 { "" } else { "s" }
                    ),
                    false,
                );
                self.promote = None;
                self.rescan();
            }
            Err(error) => {
                if let Some(promote) = &mut self.promote {
                    promote.error = Some(format!(
                        "Written to {source}, but the project was not updated: {error}"
                    ));
                }
                self.rescan();
            }
        }
    }

    /// The sources card and the Promote to library… card.
    pub fn dialogs(&mut self, ctx: &egui::Context) {
        if self.card {
            self.sources_card(ctx);
        }
        if self.promote.is_some() {
            self.promote_card(ctx);
        }
    }

    fn sources_card(&mut self, ctx: &egui::Context) {
        let mut action = None;
        let settings_path = self.dirs.as_ref().map(UserDirs::settings_path);
        let id = egui::Id::unique("library-sources-card");
        if scrim(ctx, id) {
            self.card = false;
            return;
        }
        let close = ui_kit::Window::new(id, "library", "Library sources").show_body(ctx, |ui| {
            body(ui, |ui| {
                if self.sources.is_empty() {
                    kit::status(
                        ui,
                        "No library folders yet. Add a folder that holds a sparksmith-library.json, or make a new one.",
                        Tone::Dim,
                    );
                }
                for (at, source) in self.sources.iter().enumerate() {
                    ui.push_id(("library-source", at), |ui| {
                        kit::section(ui, "source", &source.name, true, None, |ui| {
                            let path = source.setting.path.display().to_string();
                            kit::value_row(ui, "Folder", &folder_name(&source.setting.path));
                            match &source.status {
                                Status::Ready { index, .. } => {
                                    kit::value_row(
                                        ui,
                                        "Status",
                                        &format!(
                                            "{} · {}",
                                            source.secondary(),
                                            match index {
                                                IndexState::Cached => "index cached",
                                                IndexState::Rebuilt => "index rebuilt",
                                                IndexState::Uncached(_) => "index not cached",
                                            }
                                        ),
                                    );
                                }
                                Status::Loading => {
                                    kit::value_row(ui, "Status", "loading…");
                                }
                                _ => {
                                    kit::warning_row(ui, &source.not_searchable());
                                }
                            }
                            let mut enabled = source.setting.enabled;
                            if kit::check_row(ui, "Search this source", &mut enabled) {
                                action = Some(CardAction::Enabled(at, enabled));
                            }
                            let mut writable = source.setting.writable;
                            if kit::check_row(ui, "Promote may write here", &mut writable) {
                                action = Some(CardAction::Writable(at, writable));
                            }
                            kit::actions(ui, |ui| {
                                if ui_kit::button(ui, "Remove", Button::Normal)
                                    .on_hover_text("Stop using this folder; its files stay on disk")
                                    .clicked()
                                {
                                    action = Some(CardAction::Remove(at));
                                }
                                if ui_kit::button(ui, REVEAL, Button::Normal)
                                    .on_hover_text(&path)
                                    .clicked()
                                {
                                    action = Some(CardAction::Reveal(source.setting.path.clone()));
                                }
                            });
                        });
                    });
                }
                kit::note(
                    ui,
                    "Sources, favourites and recents are yours, kept in your user settings, never in a project.",
                )
                .on_hover_text(
                    settings_path
                        .as_ref()
                        .map_or_else(String::new, |p| p.display().to_string()),
                );
                if let Some(problem) = &self.problem {
                    kit::refusal_wrapped(ui, problem);
                }
                kit::rule(ui);
                kit::actions(ui, |ui| {
                    if kit::primary(ui, "Add folder…", !self.picking).clicked() {
                        action = Some(CardAction::Add);
                    }
                    if ui_kit::button(ui, "New library…", Button::Enabled(!self.picking))
                        .on_hover_text("Make an empty library in a folder you choose")
                        .clicked()
                    {
                        action = Some(CardAction::Create);
                    }
                    if ui_kit::button(ui, "Rescan", Button::Normal)
                        .on_hover_text("Re-read every folder and refresh its index")
                        .clicked()
                    {
                        action = Some(CardAction::Rescan);
                    }
                });
            });
        });
        if close {
            self.card = false;
        }
        match action {
            Some(CardAction::Remove(at)) => self.remove(at),
            Some(CardAction::Enabled(at, on)) => self.set_enabled(at, on),
            Some(CardAction::Writable(at, on)) => self.set_writable(at, on),
            Some(CardAction::Add) => self.pick(false),
            Some(CardAction::Create) => self.pick(true),
            Some(CardAction::Rescan) => self.rescan(),
            Some(CardAction::Reveal(path)) => reveal(&path),
            None => {}
        }
    }

    fn promote_card(&mut self, ctx: &egui::Context) {
        let writable = self.writable();
        let Some(promote) = &mut self.promote else {
            return;
        };
        let mut write = false;
        let mut cancel = false;
        let mut sources = false;
        let title = format!("Promote {} to a library", promote.name);
        let close = ui_kit::Window::new(egui::Id::unique("library-promote"), "library", &title)
            .show_body(ctx, |ui| {
                body(ui, |ui| {
                    kit::value_row(
                        ui,
                        "Component",
                        &format!("{} · {}", promote.name, promote.component.revision),
                    );
                    if writable.is_empty() {
                        kit::warning_row(
                            ui,
                            "No library source accepts writes. Add a library folder and allow promoting to it.",
                        );
                        kit::actions(ui, |ui| {
                            sources = ui_kit::button(ui, "Library sources…", Button::Normal)
                                .clicked();
                        });
                    } else {
                        let options: Vec<(Option<LibraryId>, String)> = writable
                            .iter()
                            .map(|(l, n)| (Some(*l), n.clone()))
                            .collect();
                        kit::choice_row(ui, "Library", &mut promote.target, &options);
                    }
                    if let Some((_, _, Ok(plan))) = &promote.plan {
                            let records = plan.bundle.records.len();
                            let new = plan.origins.len();
                            kit::value_row(
                                ui,
                                "Revisions",
                                &format!("{records} · {new} to write"),
                            );
                            kit::section(
                                ui,
                                "promote-records",
                                "What is written",
                                true,
                                Some(records),
                                |ui| {
                                    let written: std::collections::BTreeSet<_> = plan
                                        .origins
                                        .iter()
                                        .map(|o| (o.origin.lineage, o.origin.revision))
                                        .collect();
                                    for record in &plan.bundle.records {
                                        let state = if written
                                            .contains(&(record.lineage, record.revision))
                                        {
                                            "new"
                                        } else {
                                            "already in the library"
                                        };
                                        kit::value_row(
                                            ui,
                                            kind_label(record.kind),
                                            &format!(
                                                "{} · {} · {state}",
                                                record.meta.name, record.revision
                                            ),
                                        );
                                    }
                                },
                            );
                            kit::note(
                                ui,
                                "Each revision is written once as its own file; a file already in the library with equal content is kept. The project records where each revision went, as one undo step.",
                            );
                    }
                    if promote.writing.is_some() {
                        kit::status(ui, "Writing to the library…", Tone::Note);
                    }
                    if let Some(error) = promote.error.as_deref().or_else(|| {
                        promote.plan.as_ref().and_then(|(_, _, result)| result.as_ref().err().map(String::as_str))
                    }) {
                        kit::refusal_wrapped(ui, error);
                    }
                    kit::rule(ui);
                    let ready = promote.writing.is_none()
                        && matches!(promote.plan, Some((_, _, Ok(_))));
                    kit::actions(ui, |ui| {
                        write = kit::primary(ui, "Promote", ready).clicked() && ready;
                        cancel = ui_kit::button(ui, "Cancel", Button::Normal).clicked();
                    });
                });
            });
        if sources {
            self.card = true;
        }
        // Closing would abandon recording the origins of a write in flight,
        // so the card stays until the write reports.
        if (close || cancel) && promote.writing.is_none() {
            self.promote = None;
        } else if write {
            self.start_write();
        }
    }
}

/// How the promote preview names a record's kind.
fn kind_label(kind: sparksmith_core::DefinitionKind) -> &'static str {
    use sparksmith_core::DefinitionKind as K;
    match kind {
        K::Component => "Component",
        K::Symbol => "Symbol",
        K::Package => "Package",
        K::Footprint => "Footprint",
        K::Binding => "Binding",
        K::QuantityKind => "Quantity kind",
        K::Field => "Field",
        K::Part => "Part",
        K::Model => "3D model",
        K::PackageRow => "Package template row",
    }
}

/// A dialog body inset like the file workflow's.
fn body(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let t = sparksmith_ui::theme::Tokens::get();
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(t.space_12 as i8, t.space_8 as i8))
        .show(ui, |ui| {
            ui.set_min_width(380.0);
            kit::form(ui, add);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::catalog::EntryKey;

    fn manifest(library: u128, name: &str) -> String {
        format!(
            "{{\"format\":{},\"library\":\"{:032x}\",\"name\":\"{name}\"}}",
            folder::FOLDER_FORMAT,
            library
        )
    }

    fn write(dir: &Path, text: &str) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join(folder::MANIFEST_FILE), text)
    }

    fn setting(path: PathBuf, enabled: bool) -> SourceSetting {
        SourceSetting {
            path,
            enabled,
            writable: true,
            name: None,
        }
    }

    /// A source that cannot be searched is listed with io's reason, never
    /// dropped: a missing folder, a corrupt manifest, another format and a
    /// source turned off.
    #[test]
    fn unusable_sources_keep_their_typed_reason() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("cache");
        let missing = load(&setting(dir.path().join("gone"), true), Some(&cache));
        assert!(matches!(
            missing.status,
            Status::Disabled(Disabled::PathMissing)
        ));
        assert_eq!(missing.name, "gone");
        assert_eq!(missing.secondary(), "path missing");
        // A folder without its manifest says the same, and what to do.
        let bare = dir.path().join("bare");
        std::fs::create_dir(&bare)?;
        for source in [&missing, &load(&setting(bare, true), Some(&cache))] {
            assert_eq!(
                source.not_searchable(),
                "Not searchable: the folder or its sparksmith-library.json is missing; restore it or use Remove"
            );
        }

        let corrupt = dir.path().join("corrupt");
        write(&corrupt, "{ not json")?;
        let view = load(&setting(corrupt, true), Some(&cache));
        assert!(matches!(
            view.status,
            Status::Disabled(Disabled::Malformed(_))
        ));
        assert!(view.secondary().starts_with("unreadable manifest: "));

        let newer = dir.path().join("newer");
        write(
            &newer,
            &manifest(2, "Newer").replace(
                &format!("\"format\":{}", folder::FOLDER_FORMAT),
                "\"format\":99",
            ),
        )?;
        let view = load(&setting(newer, true), Some(&cache));
        assert_eq!(view.reason().as_deref(), Some("unsupported format v99"));

        let off = dir.path().join("off");
        write(&off, &manifest(3, "Team parts"))?;
        let view = load(&setting(off, false), Some(&cache));
        assert_eq!(view.name, "Team parts", "the manifest names it");
        assert_eq!(view.reason().as_deref(), Some("turned off"));
        Ok(())
    }

    /// Two configured folders with one library id: the second is not
    /// searched and says which folder holds it.
    #[test]
    fn a_second_folder_of_the_same_library_is_not_searched() {
        let ready = |path: &str| {
            let root = PathBuf::from(path);
            SourceView {
                setting: setting(root.clone(), true),
                name: "Team".into(),
                status: Status::Ready {
                    folder: Folder {
                        root,
                        manifest: folder::Manifest {
                            format: folder::FOLDER_FORMAT,
                            library: LibraryId(5),
                            name: "Team".into(),
                            default_licence: None,
                        },
                    },
                    catalog: Arc::new(SourceCatalog::default()),
                    index: IndexState::Rebuilt,
                },
            }
        };
        let mut sources = vec![ready("/a"), ready("/b")];
        mark_duplicates(&mut sources);
        assert!(sources[0].ready());
        assert_eq!(sources[1].reason().as_deref(), Some("same library as /a"));
    }

    /// The dragged Browser width is kept per user and read back by the
    /// next session; a width the settings would refuse is not kept.
    #[test]
    fn the_browser_width_persists_per_user() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let dirs = UserDirs {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
        };
        let mut sources = LibrarySources::new(Some(dirs.clone()));
        assert_eq!(sources.browser_width(), None);
        sources.set_browser_width(333.0);
        sources.set_browser_width(f32::NAN);
        sources.set_browser_width(-4.0);
        sources.wait()?;
        assert_eq!(sources.problem(), None);
        assert_eq!(sources.browser_width(), Some(333.0));
        let again = LibrarySources::new(Some(dirs.clone()));
        assert_eq!(again.browser_width(), Some(333.0));
        assert_eq!(
            settings::read_settings(&dirs.settings_path())?.browser_width,
            Some(333.0)
        );
        Ok(())
    }

    /// A settings file that cannot be read (a newer format, a bad byte) is
    /// reported at startup and never saved over: changes to the keymap,
    /// sources, favourites or width keep working in memory only.
    #[test]
    fn unreadable_settings_are_reported_and_never_overwritten()
    -> Result<(), Box<dyn std::error::Error>> {
        for text in [
            "{\"format\":2,\"sources\":[],\"favourites\":[],\"recent\":[]}",
            "{\"format\":1,\"sources\":[",
        ] {
            let dir = tempfile::tempdir()?;
            let dirs = UserDirs {
                config: dir.path().join("config"),
                cache: dir.path().join("cache"),
            };
            std::fs::create_dir_all(&dirs.config)?;
            std::fs::write(dirs.settings_path(), text)?;
            let mut sources = LibrarySources::new(Some(dirs.clone()));
            let notices = sources.take_notices();
            assert!(
                notices
                    .iter()
                    .any(|n| n.error && n.text.contains("does not save over that file")),
                "{notices:?}"
            );
            sources.set_browser_width(333.0);
            sources.toggle_favourite(EntryKey::Library {
                library: LibraryId(1),
                lineage: SourceLineageId(2),
            });
            let library = dir.path().join("team");
            write(&library, &manifest(0x42, "Team parts"))?;
            sources.add(library)?;
            sources.wait()?;
            assert_eq!(sources.browser_width(), Some(333.0), "kept in memory");
            assert!(
                sources
                    .problem()
                    .is_some_and(|p| p.contains("could not be read"))
            );
            assert_eq!(std::fs::read_to_string(dirs.settings_path())?, text);
            assert_eq!(std::fs::read_dir(&dirs.config)?.count(), 1, "no stray file");
        }
        Ok(())
    }

    /// Favourites and recents of library items are keyed by their library
    /// identity, bounded, persisted per user and read back by the next
    /// session. A project-only entry's key names something else in every
    /// project, so it ranks for the open project only: never written, and
    /// forgotten when another document opens. Every change bumps the
    /// generation the palette refreshes on.
    #[test]
    fn favourites_and_recents_persist_per_user() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let dirs = UserDirs {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
        };
        let folder_key = EntryKey::Library {
            library: LibraryId(1),
            lineage: SourceLineageId(2),
        };
        let project_key = EntryKey::Project {
            lineage: DefinitionId(3),
        };
        let mut sources = LibrarySources::new(Some(dirs.clone()));
        let before = sources.generation();
        sources.toggle_favourite(folder_key);
        assert!(sources.generation() != before);
        sources.used(folder_key);
        for lineage in 10..10 + MAX_RECENT as u128 {
            sources.used(EntryKey::Library {
                library: LibraryId(1),
                lineage: SourceLineageId(lineage),
            });
        }
        sources.used(folder_key);
        let before = sources.generation();
        sources.used(project_key);
        sources.toggle_favourite(project_key);
        assert!(sources.generation() != before);
        let context = sources.context();
        assert_eq!(context.recent.first(), Some(&project_key), "ranked now");
        assert!(context.favourites.contains(&project_key));
        sources.wait()?;
        assert_eq!(sources.problem(), None);

        let again = LibrarySources::new(Some(dirs.clone()));
        assert!(again.is_favourite(&folder_key));
        let context = again.context();
        assert_eq!(context.recent.len(), MAX_RECENT);
        assert_eq!(context.recent.first(), Some(&folder_key));
        assert_eq!(
            context.recent.iter().filter(|k| **k == folder_key).count(),
            1,
            "a recent is listed once"
        );
        assert!(context.favourites.contains(&folder_key));
        assert!(
            !context.recent.contains(&project_key) && !context.favourites.contains(&project_key),
            "project-only marks are never kept per user"
        );
        let stored = settings::read_settings(&dirs.settings_path())?;
        assert!(
            stored
                .recent
                .iter()
                .chain(&stored.favourites)
                .all(|k| matches!(k, EntryKey::Library { .. }))
        );

        sources.forget_project();
        assert!(!sources.context().recent.contains(&project_key));
        let mut again = again;
        again.toggle_favourite(folder_key);
        again.wait()?;
        assert!(!LibrarySources::new(Some(dirs)).is_favourite(&folder_key));
        Ok(())
    }

    /// Adding a folder persists the source and scans it off the UI thread;
    /// the same folder twice is refused; removing it keeps its files.
    #[test]
    fn sources_are_added_scanned_and_removed() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let dirs = UserDirs {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
        };
        let library = dir.path().join("team");
        write(&library, &manifest(0x42, "Team parts"))?;
        let mut sources = LibrarySources::new(Some(dirs.clone()));
        sources.add(library.clone())?;
        assert!(matches!(sources.sources()[0].status, Status::Loading));
        assert!(sources.add(library.clone()).is_err());
        // Non-canonical spellings (e.g. `..` segments or Windows 8.3 short paths)
        // resolve to the same canonical source and are refused as duplicates.
        let alias = library.join(".").join("..").join("team");
        assert!(sources.add(alias).is_err());
        assert_eq!(
            sources.sources()[0].setting.path,
            std::fs::canonicalize(&library)?
        );
        sources.wait()?;
        let view = &sources.sources()[0];
        assert_eq!(view.name, "Team parts");
        assert!(
            !matches!(view.status, Status::Disabled(_) | Status::Loading),
            "a valid manifest is never disabled: {:?}",
            view.status
        );
        let reread = settings::read_settings(&dirs.settings_path())?;
        assert_eq!(reread.sources.len(), 1);
        sources.set_enabled(0, false);
        sources.wait()?;
        assert_eq!(sources.sources()[0].reason().as_deref(), Some("turned off"));
        assert!(sources.context().sources.is_empty());
        sources.remove(0);
        sources.wait()?;
        assert!(sources.sources().is_empty());
        assert!(library.join(folder::MANIFEST_FILE).exists());
        assert!(
            settings::read_settings(&dirs.settings_path())?
                .sources
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn folder_picks_are_component_entries_of_a_folder() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::from_file(sparksmith_core::format::EditorFile {
            version: sparksmith_core::format::FILE_VERSION,
            project: sparksmith_core::catalog::synthetic::project(
                2,
                &sparksmith_core::NewBoard::fixture(),
            )?,
            drafts: Default::default(),
        })?;
        let QueryResult::Search(report) = engine.query(Query::Search {
            query: String::new(),
            limit: None,
            include_drafts: false,
            filters: Vec::new(),
            natural_language: false,
        })?
        else {
            return Err("not a search".into());
        };
        let mut entry = report.results.first().ok_or("an entry")?.entry.clone();
        assert_eq!(FolderPick::of(&entry), None, "a project entry");
        entry.source = sparksmith_core::catalog::Source::Library(LibraryId(4));
        entry.source_lineage = Some(SourceLineageId(5));
        entry.revision = Some(Revision(2));
        assert_eq!(
            FolderPick::of(&entry),
            Some(FolderPick {
                library: LibraryId(4),
                lineage: SourceLineageId(5),
                revision: Revision(2),
                name: entry.name.clone(),
            })
        );
        entry.kind = sparksmith_core::DefinitionKind::Part;
        assert!(
            FolderPick::of(&entry).is_some(),
            "a folder Part places its component with the Part assigned"
        );
        entry.kind = sparksmith_core::DefinitionKind::Symbol;
        assert_eq!(FolderPick::of(&entry), None);
        Ok(())
    }

    #[test]
    fn the_other_revision_choice_shows_the_sentence_without_the_code() {
        assert_eq!(
            choice_text("library.other_revision: the project holds r1; Team offers r2."),
            "the project holds r1; Team offers r2."
        );
        assert_eq!(choice_text("something else"), "something else");
    }

    #[test]
    fn the_other_revision_refusal_is_recognised_by_its_code() {
        assert!(is_other_revision(&sparksmith_core::Error::Conflict(
            format!("{OTHER_REVISION}: the project holds r1 of this lineage")
        )));
        assert!(!is_other_revision(&sparksmith_core::Error::Conflict(
            "locked".into()
        )));
        assert!(!is_other_revision(&sparksmith_core::Error::Invalid(
            OTHER_REVISION.into()
        )));
    }

    /// The bundle of `root` promoted from `author` to library 7.
    fn promoted(
        author: &mut Engine,
        root: sparksmith_core::DefinitionRef,
        from: u128,
    ) -> Result<Bundle, Box<dyn std::error::Error>> {
        let fresh: Vec<SourceLineageId> = (from..from + 64).map(SourceLineageId).collect();
        let QueryResult::Promote(plan) = author.query(Query::PromotePreview {
            root,
            library: LibraryId(7),
            name: "Sample Parts".into(),
            fresh: fresh.clone(),
        })?
        else {
            return Err("not a promote plan".into());
        };
        apply(
            author,
            Operation::Library(LibraryCommand::Promote {
                root,
                library: LibraryId(7),
                name: "Sample Parts".into(),
                fresh,
            }),
        )?;
        Ok(plan.bundle)
    }

    /// "Update project copy" reports the import it made, so cancelling the
    /// review undoes exactly it; narrowed to one instance, the review moves
    /// only that one. A revision already in the project reports no import.
    #[test]
    fn update_project_copy_reports_its_import_for_cancel() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut author = Engine::demo()?;
        let component = author
            .project()
            .library
            .latest_components()
            .first()
            .map(|c| ComponentRef::new(c.id, c.revision))
            .ok_or("a component")?;
        let first = promoted(&mut author, component.erased(), 1)?;
        let mut design = Engine::default();
        let mut placed = Vec::new();
        for x in [0.0, 30.0] {
            match place(&mut design, first.clone(), [x, 0.0], OtherRevision::Refuse)? {
                Placed::Placed { instance, .. } => placed.push(instance),
                other => return Err(format!("unexpected {other:?}").into()),
            }
        }
        let Outcome::Published { revisions } = apply(
            &mut author,
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![component.id],
                close: false,
            }),
        )?
        else {
            return Err("not published".into());
        };
        let second = promoted(&mut author, revisions[0], 100)?;
        // Placing the newer revision is refused with the plain sentence.
        match place(
            &mut design,
            second.clone(),
            [60.0, 0.0],
            OtherRevision::Refuse,
        )? {
            Placed::OtherRevision { message } => {
                assert!(message.starts_with("This project uses "), "{message}");
                assert!(
                    message.contains("from Sample Parts; the library now has r2."),
                    "{message}"
                );
            }
            other => return Err(format!("unexpected {other:?}").into()),
        }
        let before = design.revision();
        let kept = design.project().clone();
        let only = [placed[0]];
        let import = import_for_update(&mut design, second.clone(), Some(&only))?;
        assert_eq!(import.imported, Some(design.revision()));
        assert_ne!(design.revision(), before);
        match &import.change {
            Some(Change::ComponentRevision {
                instances, target, ..
            }) => {
                assert_eq!(instances, &vec![placed[0]], "only the chosen instance");
                assert_eq!(target.revision, Revision(2));
            }
            other => return Err(format!("unexpected {other:?}").into()),
        }
        // Cancel: the app undoes the import, and the project is as before.
        design.undo()?;
        assert_eq!(design.project(), &kept);
        // Imported and kept, a second Update project copy copies nothing.
        import_for_update(&mut design, second.clone(), None)?;
        let again = import_for_update(&mut design, second, None)?;
        assert_eq!(again.imported, None, "nothing new to undo");
        match &again.change {
            Some(Change::ComponentRevision { instances, .. }) => assert_eq!(instances.len(), 2),
            other => return Err(format!("unexpected {other:?}").into()),
        }
        Ok(())
    }

    /// The icons the Browser and cards use exist in Solidcraft's set.
    #[test]
    fn library_icons_resolve() {
        for name in [
            "library",
            "folder",
            "status_warning",
            "component",
            "list",
            "star",
            "update",
        ] {
            assert!(
                !sparksmith_ui::icon_svg::resolve(name).placeholder,
                "{name}"
            );
        }
    }

    /// A folder item opens read-only through the Component workspace: the
    /// part editor asks for the read, the bundle is read and inspected on a
    /// worker into a scratch engine, and nothing reaches the project. The
    /// inspect report is what the catalog strip summarises.
    #[test]
    fn a_folder_item_opens_as_a_read_only_preview() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample");
        let created = folder::create_folder(&path, "Sample Parts")?;
        let author = Engine::demo()?;
        let component = *author
            .project()
            .library
            .latest_components()
            .first()
            .ok_or("component")?;
        let name = component.meta.name.clone();
        let root = ComponentRef::new(component.id, component.revision).erased();
        let fresh: Vec<SourceLineageId> = (1..=64u128).map(|n| SourceLineageId(n << 8)).collect();
        let QueryResult::Promote(plan) = author.query(Query::PromotePreview {
            root,
            library: created.manifest.library,
            name: "Sample Parts".into(),
            fresh,
        })?
        else {
            return Err("not a promote plan".into());
        };
        folder::write_bundle(&created, &plan.bundle)?;

        let mut sources = LibrarySources::new(Some(UserDirs {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
        }));
        sources.add(path)?;
        sources.wait()?;
        let entry = sources
            .context()
            .sources
            .first()
            .and_then(|c| c.entries.iter().find(|e| e.name == name).cloned())
            .ok_or("folder entry")?;
        let pick = FolderPick::of(&entry).ok_or("pick")?;
        let ready = sources
            .sources()
            .iter()
            .find_map(|s| match &s.status {
                Status::Ready { folder, .. } => Some(folder.clone()),
                _ => None,
            })
            .ok_or("a ready source")?;
        let designer = Engine::default();
        let before = designer.document().clone();
        let mut editor = crate::part_editor::PartEditor::default();
        editor.open_folder(pick.clone());
        assert_eq!(
            editor
                .folder_subject()
                .map(|(p, r)| (p.clone(), r.is_some())),
            Some((pick.clone(), false)),
            "reading"
        );
        let receiver =
            crate::part_editor::spawn_preview(ready, pick.clone(), egui::Context::default());
        editor.preview_loading(&pick, receiver);
        for _ in 0..2000 {
            editor.tick();
            if editor.is_read_only() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(editor.is_read_only(), "the preview was built");
        let (shown, report) = editor.folder_subject().ok_or("a folder subject")?;
        assert_eq!(shown, &pick);
        let report = report.ok_or("an inspect report")?;
        assert_eq!(report.entry.name, name);
        assert_eq!(report.entry.source_lineage, Some(pick.lineage));
        assert_eq!(designer.document(), &before);
        assert!(sources.take_bundles().is_empty(), "nothing was imported");
        Ok(())
    }

    /// First launch auto-provisions `"My Local Library"` (`<data>/local-library`),
    /// indexes it ready and writable; removing it sets `default_local_library_dismissed`
    /// so the next launch does not recreate or re-add it.
    #[test]
    fn default_local_library_auto_provisions_and_respects_removal()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let dirs = UserDirs {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
        };
        let local_dir = dir
            .path()
            .join("data")
            .join(settings::DEFAULT_LOCAL_LIBRARY_DIR);

        let mut sources = LibrarySources::new(Some(dirs.clone()));
        sources.ensure_default_local_library_at(local_dir.clone());
        sources.wait()?;

        assert_eq!(sources.sources().len(), 1);
        assert_eq!(
            sources.sources()[0].name,
            settings::DEFAULT_LOCAL_LIBRARY_NAME
        );
        assert!(sources.sources()[0].setting.writable);
        assert!(sources.sources()[0].ready());
        assert!(local_dir.join(folder::MANIFEST_FILE).is_file());

        let saved = settings::read_settings(&dirs.settings_path())?;
        assert_eq!(saved.sources.len(), 1);
        assert!(!saved.library.default_local_library_dismissed);
        assert!(saved.library.auto_save_designed_parts);

        // User explicitly removes "My Local Library" -> dismissed flag persisted.
        sources.remove(0);
        sources.wait()?;
        assert!(sources.sources().is_empty());
        let saved = settings::read_settings(&dirs.settings_path())?;
        assert!(saved.sources.is_empty());
        assert!(saved.library.default_local_library_dismissed);

        // Next launch: does NOT re-add "My Local Library".
        let mut next_launch = LibrarySources::new(Some(dirs.clone()));
        next_launch.ensure_default_local_library_at(local_dir.clone());
        next_launch.wait()?;
        assert!(
            next_launch.sources().is_empty(),
            "dismissed default local library must not be re-added on next launch"
        );
        Ok(())
    }

    /// Hub online catalog defaults to enabled (`DEFAULT_REGISTRY_URL`), while
    /// explicit user opt-out (`enabled: false`) persists across launches.
    #[test]
    fn hub_registry_defaults_enabled_and_preserves_explicit_opt_out()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let dirs = UserDirs {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
        };
        let mut sources = LibrarySources::new(Some(dirs.clone()));
        let default_reg = sources.registry_setting();
        assert_eq!(default_reg.url, settings::DEFAULT_REGISTRY_URL);
        assert!(default_reg.enabled);

        // User explicitly turns off online search in Settings › Libraries.
        sources.set_registry(settings::DEFAULT_REGISTRY_URL, false)?;
        sources.wait()?;
        assert!(!sources.registry_setting().enabled);
        assert!(sources.online().is_none());

        // Persisted opt-out survives restart.
        let reloaded = LibrarySources::new(Some(dirs));
        assert!(!reloaded.registry_setting().enabled);
        Ok(())
    }
}
