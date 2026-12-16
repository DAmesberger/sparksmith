//! Production files…: the docked dialog that checks the board for
//! fabrication and writes the production set (docs/fabrication-output.md).
//!
//! The dialog picks the fabrication profile to check against (the board's
//! own rules, a shipped profile or one of the user's), shows the
//! pre-flight report (`fabrication.preflight`) grouped by kind, and writes
//! Gerber, drill, job, assembly and drawing files as a folder or one ZIP
//! through `sparksmith_io::fabrication::export`, the call the CLI and
//! automation use too. Findings are ticked one by one, as a Shift-click
//! run or as a whole group, and waived with one optional reason (required
//! when Settings says so): the reason form
//! opens under the row or group where the waiving started, and one
//! `fabrication.waive` with every ticked key is one undo step. Restore
//! (`fabrication.unwaive`) undoes one waiver. Writing files is an external
//! effect and is not undone.
//!
//! The pre-flight check and the export run off the UI thread on a snapshot
//! of the document (shared handles, no copy). A report computed for an
//! older document, other check settings or another profile is dropped and
//! computed again; an
//! export keeps the snapshot it started from.
use super::PcbEditor;
use crate::app::help_sheet;
use crate::kit::{
    self, PickResponse, PickRow, Tick,
    card::{CardResponse, Subject},
    dialog::{DialogAction, DialogPanel},
    severity::Level,
    toast,
};
use crate::refusal::{self, Origin};
use egui::Ui;
use sparksmith_assist::fab_order::{
    FabGateStatus, FabOrderReceipt, FabProfileGateReport, FabProviderConfig, FabProviderId,
    FabProvidersManifest, FabUploadOptions, build_verified_fab_zip,
    check_fab_profile_compatibility, fetch_fab_providers_manifest, get_aisler_project_id,
    read_project_aisler_id, set_aisler_project_id, upload_fab_order, validate_provider_url,
};
use sparksmith_core::fabrication::mixed_panel::MixedPanelSuggestRequest;
use sparksmith_core::fabrication::panel_suggest::{self, DepanelPreference, PanelSuggestRequest};
use sparksmith_core::fabrication::{
    self, BottomRotation, FabricationCommand, FabricationOptions, PlacementOrigin, PreflightItem,
    PreflightReport, ProfileChoice, ReleaseCapabilities, ReleaseKind, ReleasePlan,
};
use sparksmith_core::issues::Severity;
use sparksmith_core::library::Drafts;
use sparksmith_core::model::Document;
use sparksmith_core::model::panel::{DepanelMethod, MAX_PANEL_DIM, PanelLayout, PanelSpec};
use sparksmith_core::model::production::waiver_words;
use sparksmith_core::rules::RuleProfile;
use sparksmith_core::units::Nm;
use sparksmith_core::{Engine, Operation, ReportKey};
use sparksmith_io::fabrication::{
    ExportReport, ExportRequest, MixedPanelBoard, MixedPanelExportRequest, MixedPanelPlan,
    Progress, export_mixed_panel_staged, mixed_panel_input_fingerprint, plan_mixed_panel,
};
use sparksmith_io::rule_profiles::ProfileLibrary;
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};

/// Why Export waits for a new project's name.
pub(super) const UNNAMED: &str = "Save or name the project first: the files take its name";

/// The production files' base name: the options' own, else the project's.
/// An Untitled project takes the name its first save gives it: its own
/// file's (one saved as Untitled), else the recovery file it came
/// from. A new project neither saved nor named has none (`None`): Export
/// waits for a name rather than writing "Untitled" files.
pub(super) fn files_stem(
    project: &sparksmith_core::Project,
    options: &FabricationOptions,
    file: Option<&std::path::Path>,
    origin: Option<&std::path::Path>,
) -> Option<String> {
    if options.base_name.is_some() || project.name != sparksmith_core::UNTITLED {
        return Some(fabrication::base_name(project, options).unwrap_or_else(|_| "board".into()));
    }
    let stem = file.or(origin)?.file_stem()?.to_str()?;
    Some(fabrication::stem_of(stem))
}

/// Rows a group of findings shows before "Show all".
const LIST_ROWS: usize = kit::LIST_MAX_ROWS;

pub(super) fn dialog_id() -> egui::Id {
    egui::Id::unique("pcb-production")
}

/// The profile the board is checked against.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Pick {
    /// The board's own rules (its profile snapshot, overrides and classes).
    Board,
    User(String),
}

/// Folder or one ZIP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    Folder,
    Zip,
}

/// What a pre-flight report was computed for: the document state and check
/// settings ([`Engine::report_key`]), the pick and the picked profile's
/// content, so an edited profile file is never shown as checked.
type Wanted = (ReportKey, Pick, Option<RuleProfile>);

/// A pre-flight report and what it was computed for.
type Checked = (Wanted, Result<PreflightReport, String>);

use crate::fab_suggestions::Suggested;

/// Suggestions and what they were computed for.
type SuggestedFor = (Wanted, Suggested);

enum ExportMessage {
    Progress(Progress),
    Done(Result<ExportReport, String>),
}

/// Breakaway style choice in the Panelization section (single-board grid).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum PanelDepanelChoice {
    #[default]
    VScore,
    MouseBite,
    Hybrid,
}

/// Panelization workflow mode: uniform single-board grid or mixed multi-board panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum PanelMode {
    #[default]
    Grid,
    Mixed,
}

/// Breakaway style preference for mixed-board panelization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum MixedDepanelChoice {
    #[default]
    Auto,
    VScore,
    MouseBite,
    Hybrid,
}

impl MixedDepanelChoice {
    fn preference(self) -> DepanelPreference {
        match self {
            Self::Auto => DepanelPreference::Auto,
            Self::VScore => DepanelPreference::VScore,
            Self::MouseBite => DepanelPreference::MouseBite,
            Self::Hybrid => DepanelPreference::Hybrid,
        }
    }
}

/// Cheap UI-frame staleness key for mixed-board panel suggestions so idle
/// redraws perform zero JSON serialization; exact content verification still
/// runs inside the background export worker via [`mixed_panel_input_fingerprint`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MixedPanelStalenessKey {
    active_opening: u64,
    active_content_revision: u64,
    extra_board_revisions: Vec<(String, String, u64)>,
    form_hash: u64,
}

/// One external `.sparksmith` board added to the mixed-board panel draft.
#[derive(Clone, Debug)]
pub(super) struct MixedBoardEntry {
    pub(super) id: String,
    pub(super) prefix: String,
    pub(super) path: PathBuf,
    pub(super) title: String,
    pub(super) count: String,
    pub(super) revision: u64,
    pub(super) project: sparksmith_core::Project,
    pub(super) drafts: Drafts,
}

/// Editable mixed-board panelization state inside [`PanelDraft`].
#[derive(Default)]
pub(super) struct MixedPanelDraft {
    pub(super) this_board_prefix: String,
    pub(super) this_board_count: String,
    pub(super) extra_boards: Vec<MixedBoardEntry>,
    pub(super) add_path_input: String,
    pub(super) prefer: MixedDepanelChoice,
    pub(super) max_x_mm: String,
    pub(super) max_y_mm: String,
    pub(super) plan: Option<MixedPanelPlan>,
    plan_staleness_key: Option<MixedPanelStalenessKey>,
    cached_staleness: Option<(MixedPanelStalenessKey, String, bool)>,
    suggesting: Option<(
        MixedPanelStalenessKey,
        Receiver<Result<MixedPanelPlan, String>>,
    )>,
    next_board_revision: u64,
    picking_board: Option<Receiver<Option<PathBuf>>>,
    #[cfg(test)]
    pub(super) fingerprint_eval_count: usize,
}

impl MixedPanelDraft {
    fn new() -> Self {
        Self {
            this_board_prefix: "B1".into(),
            this_board_count: "1".into(),
            extra_boards: Vec::new(),
            add_path_input: String::new(),
            prefer: MixedDepanelChoice::Auto,
            max_x_mm: "250.0".into(),
            max_y_mm: "250.0".into(),
            plan: None,
            plan_staleness_key: None,
            cached_staleness: None,
            suggesting: None,
            next_board_revision: 1,
            picking_board: None,
            #[cfg(test)]
            fingerprint_eval_count: 0,
        }
    }

    /// Load and append an additional `.sparksmith` board project to the mixed panel.
    pub(super) fn add_board_from_path(&mut self, path: PathBuf) -> Result<(), String> {
        let mut editor_file = sparksmith_io::persistence::read_project(&path)
            .map_err(|e| format!("Could not open '{}': {e}", path.display()))?;
        let mut fill_cache = sparksmith_core::layout::fill::FillCache::default();
        if let Ok(computed) =
            sparksmith_core::layout::fill::compute_stale(&editor_file.project, &mut fill_cache)
        {
            for (fill_id, copper) in computed {
                if let Some(fill) = editor_file
                    .project
                    .fills
                    .iter_mut()
                    .find(|f| f.id == fill_id)
                {
                    fill.computed = Some(copper);
                }
            }
        }
        let next_n = self.extra_boards.len() + 2;
        let id = format!("B{next_n}");
        let title = if !editor_file.project.name.trim().is_empty()
            && editor_file.project.name != sparksmith_core::UNTITLED
        {
            editor_file.project.name.clone()
        } else {
            path.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| id.clone())
        };
        let rev = self.next_board_revision;
        self.next_board_revision = self.next_board_revision.saturating_add(1);
        self.extra_boards.push(MixedBoardEntry {
            id: id.clone(),
            prefix: id,
            path,
            title,
            count: "1".into(),
            revision: rev,
            project: editor_file.project,
            drafts: editor_file.drafts,
        });
        self.plan = None;
        self.plan_staleness_key = None;
        self.cached_staleness = None;
        Ok(())
    }

    /// Poll a running background mixed-panel suggest job.
    fn poll_suggest(&mut self, error: &mut Option<String>) {
        let Some((key, rx)) = self.suggesting.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(plan)) => {
                let fp = plan.input_fingerprint.clone();
                self.plan = Some(plan);
                self.plan_staleness_key = Some(key.clone());
                self.cached_staleness = Some((key, fp, false));
                *error = None;
            }
            Ok(Err(err)) => {
                *error = Some(err);
            }
            Err(TryRecvError::Empty) => {
                self.suggesting = Some((key, rx));
            }
            Err(TryRecvError::Disconnected) => {
                *error = Some("Mixed-panel planning stopped unexpectedly".into());
            }
        }
    }

    pub(super) fn busy_suggesting(&self) -> bool {
        self.suggesting.is_some()
    }

    fn poll_board_picker(&mut self, error: &mut Option<String>) {
        let Some(rx) = &self.picking_board else {
            return;
        };
        match rx.try_recv() {
            Ok(Some(path)) => {
                self.picking_board = None;
                self.add_path_input = path.display().to_string();
                if let Err(e) = self.add_board_from_path(path) {
                    *error = Some(e);
                } else {
                    *error = None;
                }
            }
            Ok(None) | Err(TryRecvError::Disconnected) => {
                self.picking_board = None;
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    fn start_pick_board(&mut self, ctx: &egui::Context) {
        if self.picking_board.is_some() {
            return;
        }
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Add .sparksmith board to mixed panel")
            .add_filter("Sparksmith project", &["sparksmith"]);
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        if std::thread::Builder::new()
            .name("sparksmith-mixed-panel-pick".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let picked = pollster::block_on(dialog.pick_file()).map(|f| f.path().to_path_buf());
                let _ = tx.send(picked);
                repaint.request_repaint();
            }))
            .is_ok()
        {
            self.picking_board = Some(rx);
        }
    }
}

impl PanelDepanelChoice {
    fn from_method(method: &DepanelMethod) -> Self {
        match method {
            DepanelMethod::VScore => Self::VScore,
            DepanelMethod::MouseBite { .. } => Self::MouseBite,
            DepanelMethod::Hybrid => Self::Hybrid,
        }
    }

    fn preference(self) -> DepanelPreference {
        match self {
            Self::VScore => DepanelPreference::VScore,
            Self::MouseBite => DepanelPreference::MouseBite,
            Self::Hybrid => DepanelPreference::Hybrid,
        }
    }
}

/// Editable panelization draft state inside [`ProductionDialog`].
pub(super) struct PanelDraft {
    pub(super) mode: PanelMode,
    pub(super) cols: String,
    pub(super) rows: String,
    pub(super) depanel: PanelDepanelChoice,
    pub(super) rail_mm: String,
    pub(super) mixed: MixedPanelDraft,
    synced: Option<PanelSpec>,
    pub(super) error: Option<String>,
}

impl Default for PanelDraft {
    fn default() -> Self {
        Self {
            mode: PanelMode::Grid,
            cols: "2".into(),
            rows: "2".into(),
            depanel: PanelDepanelChoice::VScore,
            rail_mm: "5.0".into(),
            mixed: MixedPanelDraft::new(),
            synced: None,
            error: None,
        }
    }
}

impl PanelDraft {
    /// Sync the editable fields when the project's persisted `PanelSpec` changes
    /// (on open, after Suggest/Apply/Clear, or after Undo/Redo).
    fn sync_from(&mut self, panel: Option<&PanelSpec>) {
        if self.synced.as_ref() == panel {
            return;
        }
        self.synced = panel.cloned();
        if let Some(spec) = panel {
            if let PanelLayout::Grid { cols, rows, .. } = spec.layout {
                self.cols = cols.to_string();
                self.rows = rows.to_string();
            }
            self.depanel = PanelDepanelChoice::from_method(&spec.depanel);
            let rail_nm = spec
                .rails
                .top_nm
                .get()
                .max(spec.rails.bottom_nm.get())
                .max(spec.rails.left_nm.get())
                .max(spec.rails.right_nm.get());
            self.rail_mm = format!("{:.1}", rail_nm as f64 / 1_000_000.0);
        }
        self.error = None;
    }
}

/// Human-readable one-line summary of the active panelization state.
pub fn panel_summary(panel: Option<&PanelSpec>) -> String {
    let Some(spec) = panel else {
        return "Single board".into();
    };
    let style = match spec.depanel {
        DepanelMethod::VScore => "V-score",
        DepanelMethod::MouseBite { .. } => "Mouse-bite tabs",
        DepanelMethod::Hybrid => "Hybrid (V-score + tabs)",
    };
    match &spec.layout {
        PanelLayout::Grid { cols, rows, .. } => format!("{cols} × {rows} panel · {style}"),
        PanelLayout::Mixed { slots } => format!("{} boards panel · {style}", slots.len()),
    }
}

/// The current time as an export's creation date; `None` when the clock
/// reads before 1970.
fn export_date() -> Option<String> {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    i64::try_from(since.as_secs())
        .ok()
        .map(sparksmith_core::fabrication::iso_utc)
}

/// Build a validated [`PanelSpec`] from user inputs using the core panel
/// optimizer (`fabrication::panel_suggest::suggest`).
pub(super) fn build_panel_spec(
    project: &sparksmith_core::Project,
    cols_text: &str,
    rows_text: &str,
    depanel: PanelDepanelChoice,
    rail_mm_text: &str,
) -> Result<PanelSpec, String> {
    let cols: u32 = cols_text
        .trim()
        .parse()
        .map_err(|_| format!("Columns must be a whole number from 1 to {MAX_PANEL_DIM}"))?;
    if cols == 0 || cols > MAX_PANEL_DIM {
        return Err(format!("Columns must be between 1 and {MAX_PANEL_DIM}"));
    }
    let rows: u32 = rows_text
        .trim()
        .parse()
        .map_err(|_| format!("Rows must be a whole number from 1 to {MAX_PANEL_DIM}"))?;
    if rows == 0 || rows > MAX_PANEL_DIM {
        return Err(format!("Rows must be between 1 and {MAX_PANEL_DIM}"));
    }
    let rail_mm: f64 = rail_mm_text
        .trim()
        .parse()
        .map_err(|_| "Rail width must be a non-negative number in mm".to_owned())?;
    if !rail_mm.is_finite() || !(0.0..=100.0).contains(&rail_mm) {
        return Err("Rail width must be between 0 and 100 mm".into());
    }
    let rail_nm = Nm::from_mm_f64_rounded(rail_mm).map_err(|e| refusal::shown_error(&e))?;
    let request = PanelSuggestRequest {
        cols: Some(cols),
        rows: Some(rows),
        rail_width_nm: Some(rail_nm),
        prefer_method: depanel.preference(),
        ..Default::default()
    };
    panel_suggest::suggest(project, &request)
        .map(|s| s.spec)
        .map_err(|e| refusal::shown_error(&e))
}

/// The Production files dialog's state while it is open.
pub(super) struct ProductionDialog {
    /// The user's fab profile library, read again before an export.
    library: Option<ProfileLibrary>,
    /// The user's fab profiles as last read.
    pub(super) user_profiles: Vec<RuleProfile>,
    pub(super) pick: Pick,
    /// The picked profile's name, to name it once it is gone.
    picked_name: Option<String>,
    pub(super) format: Format,
    /// The folder chosen to hold the output folder, or the ZIP file.
    pub(super) location: Option<PathBuf>,
    /// Inline editable text buffer for the destination path.
    location_input: String,
    pub(super) options: FabricationOptions,
    /// Editable panelization fields synced to `project.production.panel`.
    pub(super) panel: PanelDraft,
    /// Floating "Order PCB…" modal state (direct workstation → fab upload).
    pub(super) order_pcb: Option<OrderPcbDialog>,
    /// Set when the person clicks "Firmware pinmap…".
    firmware_requested: bool,
    /// The current report and what it was computed for.
    pub(super) report: Option<Checked>,
    checking: Option<(Wanted, Receiver<Checked>)>,
    /// The profiles that allow what the current report needs, once
    /// checked, and the check running for them.
    pub(super) suggested: Option<SuggestedFor>,
    suggesting: Option<(Wanted, Receiver<SuggestedFor>)>,
    /// Ticked findings and the reason being typed.
    pub(super) waiving: Waiving,
    picking: Option<Receiver<Option<PathBuf>>>,
    /// When the native picker started (to detect instant portal-unavailable returns).
    picker_started: Option<std::time::Instant>,
    /// Inline status hint when the OS file picker is unavailable.
    pub(super) picker_note: Option<String>,
    exporting: Option<Receiver<ExportMessage>>,
    /// Asks the running export to stop; nothing is written then.
    stop: Arc<AtomicBool>,
    progress: Option<Progress>,
    pub(super) written: Option<ExportReport>,
    refusal: Option<String>,
    opening: bool,
}

/// Every installed fab profile the check can run under: the user's own,
/// then the shipped ones (JLCPCB, PCBWay, Standard) that no user profile of
/// the same id replaces (run 4, A22: only the board's profile and the
/// user's were offered, so a shipped one was reachable only in Rules…).
fn installed(library: Option<&ProfileLibrary>) -> Vec<RuleProfile> {
    let Some(listing) = library.and_then(|l| l.list().ok()) else {
        return Vec::new();
    };
    let mut out = listing.profiles;
    for builtin in listing.builtins {
        if !out.iter().any(|p| p.id == builtin.id) {
            out.push(builtin);
        }
    }
    out
}

impl ProductionDialog {
    /// A new dialog writing into `folder` (the project's kept production
    /// folder) when that folder still exists.
    pub(super) fn new(library: Option<ProfileLibrary>, folder: Option<PathBuf>) -> Self {
        let user_profiles = installed(library.as_ref());
        let location = folder.filter(|f| f.is_dir());
        let location_input = location
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        Self {
            library,
            user_profiles,
            pick: Pick::Board,
            picked_name: None,
            format: Format::Folder,
            location,
            location_input,
            options: FabricationOptions::default(),
            panel: PanelDraft::default(),
            order_pcb: None,
            firmware_requested: false,
            report: None,
            checking: None,
            suggested: None,
            suggesting: None,
            waiving: Waiving::default(),
            picking: None,
            picker_started: None,
            picker_note: None,
            exporting: None,
            stop: Arc::default(),
            progress: None,
            written: None,
            refusal: None,
            opening: true,
        }
    }

    /// The profile `pick` names; `Ok(None)` checks the board's own rules.
    /// A picked profile that is gone (its file deleted, renamed or no
    /// longer readable) is an error that names it, never the board's own
    /// rules: it blocks the check and the export until another is picked.
    fn profile(&self) -> Result<Option<RuleProfile>, String> {
        match &self.pick {
            Pick::Board => Ok(None),
            Pick::User(id) => self
                .user_profiles
                .iter()
                .find(|p| p.id == *id)
                .cloned()
                .map(Some)
                .ok_or_else(|| {
                    format!(
                        "‘{}’ is no longer among your fab profiles. Pick another profile",
                        self.picked_name.as_ref().unwrap_or(id)
                    )
                }),
        }
    }

    fn options_list(&self, engine: &Engine) -> Vec<(Pick, String)> {
        let mut out = vec![(
            Pick::Board,
            format!("{} · this board", engine.project().rules.profile_name()),
        )];
        // The board's own profile is the first row; the same profile
        // again would read as a second choice.
        let own = engine
            .project()
            .rules
            .profile
            .as_ref()
            .map(|p| p.id.as_str());
        out.extend(
            self.user_profiles
                .iter()
                .filter(|p| Some(p.id.as_str()) != own)
                .map(|p| (Pick::User(p.id.clone()), p.name.clone())),
        );
        if let (Pick::User(id), Err(_)) = (&self.pick, self.profile()) {
            let name = self.picked_name.as_ref().unwrap_or(id);
            out.push((self.pick.clone(), format!("{name} · missing")));
        }
        out
    }

    /// What the current report must have been computed for. A missing
    /// profile is a user pick without content, which no other state is.
    fn wanted(&self, engine: &Engine) -> Wanted {
        (
            engine.report_key(),
            self.pick.clone(),
            self.profile().ok().flatten(),
        )
    }

    /// Read the user's profiles again, so a file edited while the dialog
    /// is open is what the next check and export use. A library that no
    /// longer reads has none: what was read before is not what is there.
    fn reload_profiles(&mut self) {
        if let Some(library) = &self.library {
            self.user_profiles = installed(Some(library));
        }
    }

    /// Start or take the pre-flight report for the current document, check
    /// settings and profile content. A result for an older one is dropped.
    fn check(&mut self, ctx: &egui::Context, engine: &Engine) {
        let wanted = self.wanted(engine);
        if let Some((pending, receiver)) = &self.checking {
            match receiver.try_recv() {
                Ok(checked) => {
                    self.checking = None;
                    if checked.0 == wanted {
                        self.report = Some(checked);
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.checking = None;
                    self.report = Some((
                        wanted.clone(),
                        Err("The production check stopped unexpectedly".into()),
                    ));
                }
                Err(TryRecvError::Empty) if *pending == wanted => return,
                Err(TryRecvError::Empty) => self.checking = None,
            }
        }
        let current = self.report.as_ref().is_some_and(|(w, _)| *w == wanted);
        if current || self.checking.is_some() {
            return;
        }
        let profile = match self.profile() {
            Ok(profile) => profile,
            Err(missing) => {
                self.report = Some((wanted, Err(missing)));
                return;
            }
        };
        let document = engine.document().clone();
        let checks = *engine.check_settings();
        let (sender, receiver) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let computed = wanted.clone();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-preflight".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let report = preflight(&document, profile.as_ref(), &checks);
                let _ = sender.send((computed, report));
                repaint.request_repaint();
            }));
        match spawned {
            Ok(_) => self.checking = Some((wanted, receiver)),
            Err(error) => {
                self.report = Some((
                    wanted,
                    Err(format!("The production check could not start: {error}")),
                ));
            }
        }
    }

    /// Start or take the profile suggestions for the current report's
    /// needs, off the UI thread: the board is checked under every
    /// installed profile (the user's library, the shipped ones) as an
    /// export would check it. Nothing runs while no finding needs more of
    /// the profile; a result for another state is dropped.
    fn suggest(&mut self, ctx: &egui::Context, engine: &Engine) {
        let wanted = self.wanted(engine);
        if let Some((pending, receiver)) = &self.suggesting {
            match receiver.try_recv() {
                Ok(done) => {
                    self.suggesting = None;
                    if done.0 == wanted {
                        self.suggested = Some(done);
                    }
                }
                Err(TryRecvError::Disconnected) => self.suggesting = None,
                Err(TryRecvError::Empty) if *pending == wanted => return,
                Err(TryRecvError::Empty) => self.suggesting = None,
            }
        }
        let needs = matches!(
            self.current(engine),
            Some(Ok(report)) if report.items.iter().any(|i| i.needs.is_some())
        );
        let current = self.suggested.as_ref().is_some_and(|(w, _)| *w == wanted);
        if !needs || current || self.suggesting.is_some() {
            return;
        }
        let Ok(profile) = self.profile() else {
            return;
        };
        let document = engine.document().clone();
        let checks = *engine.check_settings();
        let library = self.library.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let computed = wanted.clone();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-profile-suggestions".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let suggested = crate::fab_suggestions::compute(
                    &document,
                    profile.as_ref(),
                    &checks,
                    library.as_ref(),
                );
                let _ = sender.send((computed, suggested));
                repaint.request_repaint();
            }));
        if spawned.is_ok() {
            self.suggesting = Some((wanted, receiver));
        }
    }

    /// The suggestions for the current report, if computed.
    pub(super) fn current_suggestions(&self, engine: &Engine) -> Option<&Suggested> {
        let wanted = self.wanted(engine);
        self.suggested
            .as_ref()
            .filter(|(w, _)| *w == wanted)
            .map(|(_, s)| s)
    }

    /// Block until the suggestions for the current state arrive (tests).
    #[cfg(test)]
    pub(super) fn wait_suggestions(&mut self, ctx: &egui::Context, engine: &Engine) {
        for _ in 0..4000 {
            self.check(ctx, engine);
            self.suggest(ctx, engine);
            if self.current_suggestions(engine).is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The report for the current document, check settings and profile
    /// content, if computed.
    pub(super) fn current(&self, engine: &Engine) -> Option<&Result<PreflightReport, String>> {
        let wanted = self.wanted(engine);
        self.report
            .as_ref()
            .filter(|(w, _)| *w == wanted)
            .map(|(_, report)| report)
    }

    /// Take a picked location.
    /// Take the picked location; returns a picked folder (not a ZIP file),
    /// for the app to keep as the project's production folder.
    fn poll_picker(&mut self) -> Option<PathBuf> {
        let receiver = self.picking.as_ref()?;
        match receiver.try_recv() {
            Ok(path) => {
                self.picking = None;
                let elapsed = self.picker_started.take().map(|t| t.elapsed());
                if let Some(path) = path {
                    self.location_input = path.display().to_string();
                    self.location = Some(path);
                    self.refusal = None;
                    self.picker_note = None;
                    if self.format == Format::Folder {
                        return self.location.clone();
                    }
                } else if cfg!(target_os = "linux")
                    && elapsed.is_some_and(|d| d < std::time::Duration::from_millis(250))
                {
                    self.picker_note = Some(
                        "System file picker is unavailable (no desktop portal). Edit the Save to path directly."
                            .into(),
                    );
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.picking = None;
                self.picker_started = None;
                self.picker_note = Some(
                    "System file picker is unavailable. Edit the Save to path directly.".into(),
                );
            }
        }
        None
    }

    /// Take export progress and the result.
    fn poll_export(&mut self, ctx: &egui::Context) {
        let Some(receiver) = &self.exporting else {
            return;
        };
        loop {
            match receiver.try_recv() {
                Ok(ExportMessage::Progress(progress)) => self.progress = Some(progress),
                Ok(ExportMessage::Done(result)) => {
                    self.exporting = None;
                    self.progress = None;
                    match result {
                        Ok(report) => {
                            toast::post(
                                ctx,
                                Level::Ok,
                                format!("Wrote {} production files", report.files.len()),
                                Vec::new(),
                            );
                            self.written = Some(report);
                            self.refusal = None;
                        }
                        Err(error) => self.refusal = Some(error),
                    }
                    return;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.exporting = None;
                    self.progress = None;
                    self.refusal = Some("The export stopped unexpectedly".into());
                    return;
                }
            }
        }
    }

    /// Ask where to write, off the UI thread: a folder that will hold the
    /// output folder, or the ZIP file.
    fn start_pick(&mut self, ctx: &egui::Context, stem: &str) {
        if self.picking.is_some() {
            return;
        }
        self.picker_note = None;
        let mut dialog = rfd::AsyncFileDialog::new();
        if let Some(dir) = self
            .location
            .as_deref()
            .and_then(|p| if p.is_dir() { Some(p) } else { p.parent() })
            .filter(|p| p.is_dir())
        {
            dialog = dialog.set_directory(dir);
        }
        let future: std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<rfd::FileHandle>> + Send>,
        > = match self.format {
            Format::Folder => Box::pin(
                dialog
                    .set_title("Choose the folder for the production files")
                    .pick_folder(),
            ),
            Format::Zip => Box::pin(
                dialog
                    .set_title("Save the production files as a ZIP")
                    .add_filter("ZIP archive", &["zip"])
                    .set_file_name(format!("{stem}-production.zip"))
                    .save_file(),
            ),
        };
        let saves = matches!(self.format, Format::Zip);
        let (sender, receiver) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-production-picker".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let mut picked = pollster::block_on(future).map(|f| f.path().to_path_buf());
                if saves {
                    picked = picked.map(crate::file_ui::chosen);
                }
                let _ = sender.send(picked);
                repaint.request_repaint();
            }));
        if spawned.is_ok() {
            self.picking = Some(receiver);
            self.picker_started = Some(std::time::Instant::now());
        } else {
            self.picker_note =
                Some("System file picker could not start. Edit the Save to path directly.".into());
        }
    }

    /// The folder or ZIP the export writes.
    pub(super) fn output(&self, stem: &str) -> Option<PathBuf> {
        let location = self.location.as_ref()?;
        Some(match self.format {
            Format::Folder => location.join(format!("{stem}-production")),
            Format::Zip if location.is_dir() => location.join(format!("{stem}-production.zip")),
            Format::Zip => location.clone(),
        })
    }

    /// Write the set from `document` off the UI thread.
    /// The files are named `stem`, the name [`files_stem`] gave.
    pub(super) fn start_export(
        &mut self,
        ctx: &egui::Context,
        document: Document,
        checks: sparksmith_core::layout::CheckSettings,
        output: PathBuf,
        stem: String,
    ) {
        if self.exporting.is_some() {
            return;
        }
        // The profile file may have changed since it was checked: export
        // only what the shown check passed.
        let checked = self.profile();
        self.reload_profiles();
        let Ok(profile) = self.profile() else {
            // The dialog names the missing profile while it is picked.
            self.refusal = None;
            return;
        };
        if checked.as_ref() != Ok(&profile) {
            self.refusal = Some(
                "The fab profile's file changed since the check; check the new rules, then export"
                    .into(),
            );
            return;
        }
        let kind = if document.project.production.panel.is_some() {
            ReleaseKind::RegularPanel
        } else {
            ReleaseKind::SingleBoard
        };
        let effective_outputs = ReleaseCapabilities::for_kind(kind).mask(self.options.outputs);
        if let Err(err) = ReleasePlan::resolve(kind, effective_outputs) {
            self.refusal = Some(refusal::shown_error(&err));
            return;
        }
        let request = ExportRequest {
            output,
            zip: self.format == Format::Zip,
            profile,
            options: FabricationOptions {
                base_name: Some(stem),
                // Dated now, as the CLI's export is: ODB++ `misc/info`
                // and the Gerber job carry it (live QA: the ODB++ dates
                // were the 1970 placeholder).
                creation_date: self.options.creation_date.clone().or_else(export_date),
                outputs: effective_outputs,
                ..self.options.clone()
            },
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Arc::clone(&stop);
        let spawned = std::thread::Builder::new()
            .name("sparksmith-production".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let mut shown = 0;
                let mut progress = |p: Progress| {
                    if stop.load(Ordering::Relaxed) {
                        return ControlFlow::Break(());
                    }
                    // Within a step it only asks whether to go on.
                    if p.step != shown {
                        shown = p.step;
                        let _ = sender.send(ExportMessage::Progress(p));
                        repaint.request_repaint();
                    }
                    ControlFlow::Continue(())
                };
                let result = sparksmith_io::fabrication::export(
                    &document.project,
                    &document.drafts,
                    &request,
                    &checks,
                    &mut progress,
                )
                .map_err(|e| export_error(&e));
                let _ = sender.send(ExportMessage::Done(result));
                repaint.request_repaint();
            }));
        match spawned {
            Ok(_) => {
                self.exporting = Some(receiver);
                self.written = None;
                self.refusal = None;
            }
            Err(error) => self.refusal = Some(format!("The export could not start: {error}")),
        }
    }

    /// The folder or ZIP the multi-variant archive export writes.
    pub(super) fn all_variants_output(&self, stem: &str) -> Option<PathBuf> {
        let location = self.location.as_ref()?;
        Some(match self.format {
            Format::Folder => location.join(format!("{stem}-all-variants")),
            Format::Zip if location.is_dir() => location.join(format!("{stem}-all-variants.zip")),
            Format::Zip => {
                let name = location
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| stem.to_owned());
                location.with_file_name(format!("{name}-all-variants.zip"))
            }
        })
    }

    /// The folder where a mixed-board panel export writes.
    pub(super) fn mixed_panel_output(&self, stem: &str) -> Option<PathBuf> {
        let location = self.location.as_ref()?;
        let base = if location.is_dir() {
            location.clone()
        } else {
            location
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| location.clone())
        };
        Some(base.join(format!("{stem}-mixed-panel")))
    }

    /// Write a multi-variant production archive (`fab/` once + `variants/<slug>/`
    /// per variant) off the UI thread.
    pub(super) fn start_export_all_variants(
        &mut self,
        ctx: &egui::Context,
        document: Document,
        checks: sparksmith_core::layout::CheckSettings,
        output: PathBuf,
        stem: String,
    ) {
        if self.exporting.is_some() {
            return;
        }
        let checked = self.profile();
        self.reload_profiles();
        let Ok(profile) = self.profile() else {
            self.refusal = None;
            return;
        };
        if checked.as_ref() != Ok(&profile) {
            self.refusal = Some(
                "The fab profile's file changed since the check; check the new rules, then export"
                    .into(),
            );
            return;
        }
        let kind = ReleaseKind::VariantsArchive {
            panelized: document.project.production.panel.is_some(),
        };
        let effective_outputs = ReleaseCapabilities::for_kind(kind).mask(self.options.outputs);
        if let Err(err) = ReleasePlan::resolve(kind, effective_outputs) {
            self.refusal = Some(refusal::shown_error(&err));
            return;
        }
        let request = ExportRequest {
            output,
            zip: self.format == Format::Zip,
            profile,
            options: FabricationOptions {
                base_name: Some(stem),
                creation_date: self.options.creation_date.clone().or_else(export_date),
                outputs: effective_outputs,
                ..self.options.clone()
            },
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Arc::clone(&stop);
        let spawned = std::thread::Builder::new()
            .name("sparksmith-variants-archive".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let mut shown = 0;
                let mut progress = |p: Progress| {
                    if stop.load(Ordering::Relaxed) {
                        return ControlFlow::Break(());
                    }
                    if p.step != shown {
                        shown = p.step;
                        let _ = sender.send(ExportMessage::Progress(p));
                        repaint.request_repaint();
                    }
                    ControlFlow::Continue(())
                };
                let result = sparksmith_io::fabrication::export_all_variants_archive(
                    &document.project,
                    &document.drafts,
                    &request,
                    &checks,
                    &mut progress,
                )
                .map(|v| ExportReport {
                    preflight: v.preflight,
                    output: v.output,
                    files: v.files,
                    timings: v.timings,
                })
                .map_err(|e| export_error(&e));
                let _ = sender.send(ExportMessage::Done(result));
                repaint.request_repaint();
            }));
        match spawned {
            Ok(_) => {
                self.exporting = Some(receiver);
                self.written = None;
                self.refusal = None;
            }
            Err(error) => self.refusal = Some(format!("The export could not start: {error}")),
        }
    }

    /// Run mixed-panel suggestion off the UI thread, caching its cheap
    /// [`MixedPanelStalenessKey`] upon completion.
    pub(super) fn start_mixed_panel_suggest(&mut self, ctx: &egui::Context, engine: &Engine) {
        if self.panel.mixed.suggesting.is_some() || self.busy() {
            return;
        }
        let parsed = match parse_mixed_panel_form(self) {
            Ok(p) => p,
            Err(err) => {
                self.panel.error = Some(err);
                return;
            }
        };
        let key = mixed_panel_staleness_key(self, engine);
        let current_doc = engine.document().clone();
        let this_prefix = self.panel.mixed.this_board_prefix.clone();
        let extra_boards = self.panel.mixed.extra_boards.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("sparksmith-mixed-panel-suggest".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let mut boards: Vec<MixedPanelBoard<'_>> =
                    Vec::with_capacity(1 + extra_boards.len());
                boards.push(MixedPanelBoard {
                    id: this_prefix.as_str(),
                    prefix: this_prefix.as_str(),
                    title: Some(current_doc.project.name.as_str()),
                    project_path: None,
                    project: &current_doc.project,
                    drafts: &current_doc.drafts,
                    count: parsed.this_board_count,
                });
                for (entry, count) in extra_boards.iter().zip(parsed.extra_counts.iter().copied()) {
                    boards.push(MixedPanelBoard {
                        id: entry.id.as_str(),
                        prefix: entry.prefix.as_str(),
                        title: Some(entry.title.as_str()),
                        project_path: entry.path.to_str(),
                        project: &entry.project,
                        drafts: &entry.drafts,
                        count,
                    });
                }
                let result = plan_mixed_panel(&boards, &parsed.request).map_err(|e| format!("{e}"));
                let _ = tx.send(result);
                repaint.request_repaint();
            }));
        match spawned {
            Ok(_) => {
                self.panel.mixed.suggesting = Some((key, rx));
                self.panel.error = None;
            }
            Err(error) => {
                self.panel.error = Some(format!("Mixed-panel suggest could not start: {error}"));
            }
        }
    }

    /// Run atomic staged mixed-panel export through the shared background
    /// export worker with live progress steps, full fingerprint check, and
    /// `ControlFlow::Break(())` cancellation (`D9`).
    pub(super) fn start_export_mixed_panel(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        output: PathBuf,
        stem: String,
    ) {
        if self.exporting.is_some() || self.panel.mixed.suggesting.is_some() {
            return;
        }
        let Some(plan) = self.panel.mixed.plan.clone() else {
            self.panel.error = Some("Run Suggest mixed panel first".into());
            return;
        };
        let parsed = match parse_mixed_panel_form(self) {
            Ok(p) => p,
            Err(err) => {
                self.panel.error = Some(err);
                return;
            }
        };
        let effective_outputs =
            ReleaseCapabilities::for_kind(ReleaseKind::MixedPanel).mask(self.options.outputs);
        if let Err(err) = ReleasePlan::resolve(ReleaseKind::MixedPanel, effective_outputs) {
            self.panel.error = Some(refusal::shown_error(&err));
            return;
        }
        let profile = match self.profile() {
            Ok(p) => p,
            Err(err) => {
                self.panel.error = Some(err);
                return;
            }
        };
        let current_doc = engine.document().clone();
        let checks = *engine.check_settings();
        let this_prefix = self.panel.mixed.this_board_prefix.clone();
        let extra_boards = self.panel.mixed.extra_boards.clone();
        let zip = self.format == Format::Zip;
        let opts = FabricationOptions {
            base_name: Some(stem.clone()),
            creation_date: self.options.creation_date.clone().or_else(export_date),
            outputs: effective_outputs,
            ..self.options.clone()
        };

        let (sender, receiver) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Arc::clone(&stop);
        let spawned = std::thread::Builder::new()
            .name("sparksmith-mixed-panel-export".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let mut shown = 0;
                let mut progress = |p: Progress| {
                    if stop.load(Ordering::Relaxed) {
                        return ControlFlow::Break(());
                    }
                    if p.step != shown {
                        shown = p.step;
                        let _ = sender.send(ExportMessage::Progress(p));
                        repaint.request_repaint();
                    }
                    ControlFlow::Continue(())
                };
                let mut boards: Vec<MixedPanelBoard<'_>> =
                    Vec::with_capacity(1 + extra_boards.len());
                boards.push(MixedPanelBoard {
                    id: this_prefix.as_str(),
                    prefix: this_prefix.as_str(),
                    title: Some(current_doc.project.name.as_str()),
                    project_path: None,
                    project: &current_doc.project,
                    drafts: &current_doc.drafts,
                    count: parsed.this_board_count,
                });
                for (entry, count) in extra_boards.iter().zip(parsed.extra_counts.iter().copied()) {
                    boards.push(MixedPanelBoard {
                        id: entry.id.as_str(),
                        prefix: entry.prefix.as_str(),
                        title: Some(entry.title.as_str()),
                        project_path: entry.path.to_str(),
                        project: &entry.project,
                        drafts: &entry.drafts,
                        count,
                    });
                }
                let req = MixedPanelExportRequest {
                    output,
                    zip,
                    stem,
                    profile,
                    options: opts,
                    boards: &boards,
                    plan: &plan,
                };
                let result = export_mixed_panel_staged(&req, &checks, &mut progress)
                    .map(|r| r.report)
                    .map_err(|e| export_error(&e));
                let _ = sender.send(ExportMessage::Done(result));
                repaint.request_repaint();
            }));
        match spawned {
            Ok(_) => {
                self.exporting = Some(receiver);
                self.written = None;
                self.refusal = None;
                self.panel.error = None;
            }
            Err(error) => {
                self.panel.error = Some(format!("Mixed-panel export could not start: {error}"));
            }
        }
    }

    /// Stop the running export: it ends at its next step, or within the
    /// read-back, and writes nothing.
    pub(super) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Whether an export is running.
    pub(super) fn busy(&self) -> bool {
        self.exporting.is_some()
    }

    /// Block until a running background mixed-panel suggest finishes (tests).
    #[cfg(test)]
    pub(super) fn wait_mixed_suggest(&mut self) {
        while self.panel.mixed.suggesting.is_some() {
            std::thread::sleep(std::time::Duration::from_millis(5));
            self.panel.mixed.poll_suggest(&mut self.panel.error);
        }
    }

    /// Block until the running export finishes (tests).
    #[cfg(test)]
    pub(super) fn wait(&mut self, ctx: &egui::Context) {
        while self.exporting.is_some() {
            std::thread::sleep(std::time::Duration::from_millis(5));
            self.poll_export(ctx);
        }
    }

    /// Block until the pre-flight report for the current state arrives
    /// (tests).
    #[cfg(test)]
    pub(super) fn wait_check(&mut self, ctx: &egui::Context, engine: &Engine) {
        for _ in 0..2000 {
            self.check(ctx, engine);
            if self.current(engine).is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// The pre-flight report of a snapshot.
fn preflight(
    document: &Document,
    profile: Option<&RuleProfile>,
    checks: &sparksmith_core::layout::CheckSettings,
) -> Result<PreflightReport, String> {
    fabrication::preflight::report(&document.project, &document.drafts, profile, checks)
        .map_err(|e| refusal::shown_error(&e))
}

/// One line for an export failure: the rule code is dropped. Files that do
/// not match the design are named with the place and both values.
fn export_error(error: &sparksmith_io::Error) -> String {
    match error {
        sparksmith_io::Error::Document(e) if e.rule() == Some(fabrication::readback::MISMATCH) => {
            refusal::clip(&e.to_string(), 600)
        }
        sparksmith_io::Error::Document(e) => refusal::shown_error(e),
        other => {
            let text = other.to_string();
            let text = match text.split_once(": ") {
                Some((code, rest)) if code.contains('.') && !code.contains(' ') => rest.to_owned(),
                _ => text,
            };
            refusal::clip(&text, 80)
        }
    }
}

/// "1.2 MB", "34.5 KB", "812 B".
pub fn size_text(bytes: usize) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    } else if b >= 1024.0 {
        format!("{:.1} KB", b / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Whether a finding is one unrouted pad (`board.unrouted`, one per pad).
fn is_unrouted(item: &sparksmith_core::fabrication::preflight::PreflightItem) -> bool {
    item.code == "board.unrouted"
}

/// "52 pads unrouted on 16 nets", or `None` when every pad is routed: the
/// one wording of the open unrouted pads, for the result line and for why
/// Export is off, so the two never count them apart (run 5, N1 follow-up).
fn unrouted_words(report: &PreflightReport) -> Option<String> {
    let open: Vec<_> = report
        .items
        .iter()
        .filter(|i| is_unrouted(i) && i.waiver.is_none())
        .collect();
    if open.is_empty() {
        return None;
    }
    let nets: std::collections::BTreeSet<_> = open
        .iter()
        .flat_map(|i| i.objects.iter())
        .filter_map(|o| match o {
            sparksmith_core::ObjectRef::Net { id } => Some(*id),
            _ => None,
        })
        .collect();
    let pads = if open.len() == 1 { "pad" } else { "pads" };
    let in_nets = if nets.len() == 1 { "net" } else { "nets" };
    Some(format!(
        "{} {pads} unrouted on {} {in_nets}",
        open.len(),
        nets.len()
    ))
}

/// "2 errors · 1 warning · 1 waived", or "No issues".
/// Unrouted pads are counted apart, by pad and by net, as Issues lists
/// them (one row per net): the same findings read "52 errors" here and "16
/// to do" in Issues before (run 4, N1). They still block the export.
pub fn report_summary(report: &PreflightReport) -> String {
    let mut parts = Vec::new();
    let unwaived = |s: Severity| {
        report
            .items
            .iter()
            .filter(|i| i.severity == s && i.waiver.is_none() && !is_unrouted(i))
            .count()
    };
    for (severity, level) in [
        (Severity::Error, Level::Error),
        (Severity::Warning, Level::Warning),
        (Severity::ToDo, Level::ToDo),
    ] {
        let n = unwaived(severity);
        if n > 0 {
            parts.push(level.count_words(n));
        }
        if severity == Severity::Error {
            parts.extend(unrouted_words(report));
        }
    }
    if report.waived > 0 {
        parts.push(format!("{} waived", report.waived));
    }
    if parts.is_empty() {
        "No issues".into()
    } else {
        parts.join(" · ")
    }
}

/// The link to the guide that says how to clear what disables Export.
const WHY_OFF: &str = "Why is Export off?";

/// Why Export is off while errors block it, counted as the result line
/// counts them: unrouted pads apart from the other errors and in the same
/// words ([`unrouted_words`]), as in "Fix or waive the 38 errors and route
/// the 52 pads unrouted on 16 nets first; 1 cannot be waived". Run 5: the
/// line said 38 errors and this said 90, the unrouted pads counted again.
fn blocked_words(report: &PreflightReport) -> String {
    let errors: Vec<_> = report
        .items
        .iter()
        .filter(|i| i.blocks() && !is_unrouted(i))
        .collect();
    let fixed_only = errors.iter().filter(|i| !i.offers_waiver()).count();
    let fix = match (errors.len(), fixed_only) {
        (0, _) => None,
        (1, 1) => Some("Fix the error".to_owned()),
        (1, _) => Some("Fix or waive the error".to_owned()),
        (n, k) if k == n => Some(format!("Fix the {}", Level::Error.count_words(n))),
        (n, _) => Some(format!("Fix or waive the {}", Level::Error.count_words(n))),
    };
    let tail = match (errors.len(), fixed_only) {
        (_, 0) => String::new(),
        (1, _) => "; it cannot be waived".to_owned(),
        (n, k) if k == n => "; they cannot be waived".to_owned(),
        (_, k) => format!("; {k} cannot be waived"),
    };
    let head = match (fix, unrouted_words(report)) {
        (Some(fix), Some(unrouted)) => format!("{fix} and route the {unrouted}"),
        (Some(fix), None) => fix,
        (None, Some(unrouted)) => format!("Route the {unrouted}"),
        // Every blocking finding is an error, unrouted or not; kept total.
        (None, None) => format!("Fix the {}", Level::Error.count_words(report.blocking)),
    };
    format!("{head} first{tail}")
}

/// Why Export is disabled, or `None` when it can run.
pub(super) fn export_blocked(
    dialog: &ProductionDialog,
    report: Option<&Result<PreflightReport, String>>,
    named: bool,
    output: Option<&PathBuf>,
) -> Option<String> {
    if dialog.busy() {
        return Some("Writing the production files…".into());
    }
    match report {
        None => return Some("Checking the design…".into()),
        Some(Err(error)) => return Some(error.clone()),
        Some(Ok(report)) if report.blocking > 0 => {
            let blocking = || report.items.iter().filter(|i| i.blocks());
            // Errors only a profile that allows the board resolves are not
            // waived: say so. Only a finding with needs is resolved by
            // another profile.
            if blocking().all(|i| !i.offers_waiver()) {
                if blocking().any(|i| i.code == "rules.no_fab_profile") {
                    return Some("Choose a fab profile first".into());
                }
                if blocking().any(|i| i.needs.is_some()) {
                    return Some(
                        "Fix the design or switch to a fab profile that allows it first".into(),
                    );
                }
            }
            return Some(blocked_words(report));
        }
        Some(Ok(_)) => {}
    }
    if !named {
        return Some(UNNAMED.into());
    }
    if output.is_none() {
        return Some("Choose where to save the files".into());
    }
    let kind = if dialog.panel.synced.is_some() {
        ReleaseKind::RegularPanel
    } else {
        ReleaseKind::SingleBoard
    };
    let effective = ReleaseCapabilities::for_kind(kind).mask(dialog.options.outputs);
    if let Err(err) = ReleasePlan::resolve(kind, effective) {
        return Some(refusal::shown_error(&err));
    }
    None
}

impl PcbEditor {
    /// Open the Production files dialog (the ribbon's Production files…).
    /// The user profile library is the config folder's `fab-profiles/`.
    pub(super) fn open_production(&mut self) {
        let library = sparksmith_io::settings::UserDirs::from_env()
            .ok()
            .and_then(|dirs| ProfileLibrary::from_dirs(&dirs).ok());
        self.open_production_in(library);
    }

    /// [`Self::open_production`] over a given library (tests).
    pub(super) fn open_production_in(&mut self, library: Option<ProfileLibrary>) {
        self.setup = None;
        self.board_settings = None;
        self.stackup = None;
        self.net_classes = None;
        self.rules = None;
        self.variants = None;
        if self.production.is_none() {
            // Auto-default saved projects to their project folder on first open
            // when no per-project production folder was previously chosen.
            let default_folder = self.production_folder.clone().or_else(|| {
                self.project_path
                    .as_deref()
                    .and_then(std::path::Path::parent)
                    .filter(|p| p.is_dir())
                    .map(std::path::Path::to_path_buf)
            });
            self.production = Some(ProductionDialog::new(library, default_folder));
        }
    }

    /// Whether the Production dialog is open.
    #[cfg(test)]
    pub(crate) fn production_open(&self) -> bool {
        self.production.is_some()
    }

    /// A production folder just chosen in the dialog, once, for the app
    /// to keep for this project.
    pub fn take_chosen_production_folder(&mut self) -> Option<PathBuf> {
        self.chosen_production_folder.take()
    }

    /// Whether the Production dialog asked to open the Firmware Pinmap Export modal.
    pub fn take_firmware_export_requested(&mut self) -> bool {
        std::mem::take(&mut self.firmware_export_requested)
    }

    pub(super) fn production_subject(&self) -> Option<Subject> {
        self.production.as_ref().map(|_| Subject::Dialog)
    }

    /// The whole subject slot while the dialog is open.
    pub(super) fn production_slot(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
    ) -> CardResponse<Operation> {
        let Some(mut dialog) = self.production.take() else {
            return CardResponse::output(None);
        };
        let ctx = ui.ctx().clone();
        if let Some(text) = refusal::claim(&ctx, Origin::Dialog(dialog_id())) {
            dialog.refusal = Some(text);
        }
        dialog.check(&ctx, engine);
        dialog.suggest(&ctx, engine);
        if let Some(folder) = dialog.poll_picker() {
            self.chosen_production_folder = Some(folder);
        }
        dialog.poll_export(&ctx);
        dialog.panel.mixed.poll_suggest(&mut dialog.panel.error);
        let stem = files_stem(
            engine.project(),
            &dialog.options,
            self.project_path.as_deref(),
            self.project_origin.as_deref(),
        );
        let output = stem.as_deref().and_then(|s| dialog.output(s));
        let report = dialog.current(engine).cloned();
        let blocked = export_blocked(&dialog, report.as_ref(), stem.is_some(), output.as_ref());
        // Why errors keep Export disabled is said in the body, under the
        // result, in the kit's wrapped refusal row: the footer's one status
        // line cut it to "Fix or waive the 38 er…" (run 6). The footer keeps
        // the export's progress.
        let errors = matches!(&report, Some(Ok(report)) if report.blocking > 0);
        let reason = blocked.clone().filter(|_| errors);
        let status = dialog
            .progress
            .as_ref()
            .map(|p| format!("Step {} of {} · {}", p.step, p.total, p.label));
        // A missing profile is named for as long as it is picked.
        let refusal_text = dialog.profile().err().or_else(|| dialog.refusal.clone());
        let panel = DialogPanel {
            kind: "Output",
            body_rows: 28.0,
            primary_disabled: blocked.as_deref(),
            refusal: refusal_text.as_deref(),
            reset_scroll: dialog.opening,
            status: status.as_deref(),
            ..DialogPanel::new(dialog_id(), "export", "Production files", "Export")
        };
        dialog.opening = false;
        let mut op = None;
        let action = panel.show(ui, |ui| {
            op = body(
                &mut dialog,
                ui,
                engine,
                report.as_ref(),
                output.as_ref(),
                stem.as_deref(),
                reason.as_deref(),
            );
        });
        let mut close = false;
        match action {
            Some(DialogAction::Cancel) => {
                dialog.stop();
                close = true;
            }
            Some(DialogAction::Primary) => {
                if let (Some(output), Some(stem_val)) = (output, stem.clone()) {
                    dialog.start_export(
                        &ctx,
                        engine.document().clone(),
                        *engine.check_settings(),
                        output,
                        stem_val,
                    );
                }
            }
            None => {}
        }
        if dialog.firmware_requested {
            dialog.firmware_requested = false;
            self.firmware_export_requested = true;
        }
        if let Some(order_op) =
            dialog.show_order_window(&ctx, engine, self.project_path.as_deref(), stem.as_deref())
        {
            op = Some(order_op);
        }
        if op.is_some() {
            refusal::mark(&ctx, Origin::Dialog(dialog_id()));
        }
        if !close {
            self.production = Some(dialog);
        }
        CardResponse::output(op)
    }
}

/// What the dialog says of a check under the shipped default, which is no
/// fabricator's own profile: to choose one before ordering. It blocks
/// nothing.
fn no_fabricators(dialog: &ProductionDialog, engine: &Engine) -> Option<String> {
    let shipped = sparksmith_io::new_project::shipped().ok()?.fab_profile;
    let picked = dialog.profile().ok()?;
    let profile = picked
        .as_ref()
        .or(engine.project().rules.profile.as_ref())
        .filter(|p| p.id == shipped && p.fabricator.is_none())?;
    Some(format!(
        "Checked against {}; choose your fabricator's profile before ordering",
        profile.name
    ))
}

/// The dialog's body; returns a waiver edit.
fn body(
    dialog: &mut ProductionDialog,
    ui: &mut Ui,
    engine: &Engine,
    report: Option<&Result<PreflightReport, String>>,
    output: Option<&PathBuf>,
    stem: Option<&str>,
    blocked: Option<&str>,
) -> Option<Operation> {
    let mut op = None;
    if let Some(p) = &dialog.progress
        && kit::summary_row(ui, p.label, Some("Stop"))
    {
        dialog.stop();
    }
    kit::section(
        ui,
        "pcb-production-check",
        "Production check",
        true,
        None,
        |ui| {
            let options = dialog.options_list(engine);
            let mut pick = dialog.pick.clone();
            if kit::choice_row(ui, "Fab profile", &mut pick, &options) && pick != dialog.pick {
                dialog.picked_name = options
                    .iter()
                    .find(|(p, _)| *p == pick)
                    .map(|(_, name)| name.clone());
                dialog.pick = pick;
                dialog.waiving = Waiving::default();
            }
            if let Some(text) = no_fabricators(dialog, engine) {
                kit::hint(
                    ui,
                    &text,
                    "It holds limits common to several fabricators. Yours can allow more or ask \
                     for more: choose its profile in Board › Rules.",
                );
            }
            match report {
                None => {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(Tokens::get().font_small));
                        kit::note(ui, "Checking the design…");
                    });
                }
                Some(Err(_)) => {}
                Some(Ok(report)) => {
                    kit::value_row(ui, "Result", &report_summary(report));
                    if let Some(reason) = blocked {
                        kit::refusal_wrapped(ui, reason);
                    }
                    if report.blocking > 0 {
                        help_sheet::guide_row(ui, WHY_OFF, "guide/export-disabled");
                    }
                    op = findings(dialog, ui, report, engine.waiver_reason_required());
                    if let Some(switch) = needs(dialog, ui, engine, report) {
                        op = Some(switch);
                    }
                }
            }
        },
    );
    kit::section(ui, "pcb-production-output", "Output", true, None, |ui| {
        let mut format = dialog.format;
        let formats = [
            (Format::Folder, "Folder".to_owned()),
            (Format::Zip, "One ZIP file".to_owned()),
        ];
        if kit::choice_row(ui, "Format", &mut format, &formats) && format != dialog.format {
            dialog.format = format;
            dialog.location = None;
            dialog.location_input.clear();
            dialog.picker_note = None;
        }
        let shown = output.map_or_else(|| "Not chosen".to_owned(), |p| p.display().to_string());
        let path_hint = match dialog.format {
            Format::Folder => "Folder path",
            Format::Zip => "ZIP file path",
        };
        // P2-7: Single merged output path row combining editable path input + Choose… CTA.
        let mut choose = false;
        let path_response = kit::row(ui, "Save to", |ui| {
            ui.horizontal(|ui| {
                let t = Tokens::get();
                let btn_w = 68.0_f32;
                let field_w = (ui.available_width() - btn_w - t.space_4).max(72.0);
                let field = ui
                    .allocate_ui_with_layout(
                        egui::vec2(field_w, t.control_height),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            kit::text_field(
                                ui,
                                "production-path",
                                &mut dialog.location_input,
                                path_hint,
                                false,
                            )
                        },
                    )
                    .inner
                    .on_hover_text(&shown);
                if ui_kit::button(ui, "Choose…", Button::Small).clicked() {
                    choose = true;
                }
                field
            })
            .inner
        });
        if path_response.changed() {
            let trimmed = dialog.location_input.trim();
            dialog.location = if trimmed.is_empty() {
                None
            } else {
                Some(PathBuf::from(trimmed))
            };
            dialog.refusal = None;
            dialog.picker_note = None;
        }
        if let Some(note) = &dialog.picker_note {
            kit::warning_row(ui, note);
        }
        if stem.is_none() {
            // A new project's files would be "Untitled": say how to name them.
            kit::hint(ui, UNNAMED, "");
        } else if output.is_none() {
            // Why Export is grey, without hovering it.
            let what = match dialog.format {
                Format::Folder => "a folder",
                Format::Zip => "a ZIP file",
            };
            kit::hint(ui, &format!("Choose {what} to save to, then Export"), "");
        }
        if choose {
            dialog.start_pick(ui.ctx(), stem.unwrap_or(sparksmith_core::UNTITLED));
        }
    });
    kit::section(ui, "pcb-production-files", "Files", false, None, |ui| {
        let kind = active_release_kind(dialog, engine.project());
        let caps = ReleaseCapabilities::for_kind(kind);
        let o = &mut dialog.options.outputs;
        let mut check_opt = |label: &str, supported: bool, flag: &mut bool| {
            if supported {
                kit::check_row(ui, label, flag);
            } else {
                ui.add_enabled_ui(false, |ui| {
                    let mut off = false;
                    kit::check_row(ui, label, &mut off);
                });
            }
        };
        check_opt("Gerber and job file", caps.gerber, &mut o.gerber);
        check_opt("Drill and drill map", caps.drill, &mut o.drill);
        check_opt("Placement and BOM", caps.assembly, &mut o.assembly);
        check_opt("PDF drawings", caps.drawings, &mut o.drawings);
        check_opt("ODB++ v8.1 archive", caps.odb, &mut o.odb);
        check_opt("IPC-2581 Rev B XML", caps.ipc2581, &mut o.ipc2581);
        if let Some(note) = ReleaseCapabilities::unsupported_note(kind) {
            kit::hint(ui, note, "");
        }
        let effective = caps.mask(*o);
        if let Err(err) = ReleasePlan::resolve(kind, effective) {
            kit::hint(ui, &refusal::shown_error(&err), "");
        }
    });
    let has_variants = !engine.project().variants.list.is_empty();
    kit::section(
        ui,
        "pcb-production-variants",
        "Assembly variants",
        has_variants,
        None,
        |ui| {
            let extra = engine.project().variants.list.len();
            let active_label = engine
                .project()
                .variants
                .active()
                .map_or("Default", |v| v.name.as_str());
            kit::value_row(ui, "Active variant", active_label);
            let count_label = if extra == 0 {
                "Default (1 build)".to_owned()
            } else {
                format!(
                    "Default + {extra} variant{}",
                    if extra == 1 { "" } else { "s" }
                )
            };
            kit::value_row(ui, "Package", &count_label);
            let all_out = stem.and_then(|s| dialog.all_variants_output(s));
            let can_export_all = blocked.is_none()
                && !dialog.busy()
                && matches!(report, Some(Ok(r)) if r.blocking == 0)
                && all_out.is_some();
            kit::actions(ui, |ui| {
                ui.add_enabled_ui(can_export_all, |ui| {
                    if ui_kit::button(ui, "Export All Variants…", Button::Normal)
                        .on_hover_text(
                            "Export shared bare-board fab/ files once plus per-variant BOM, CPL, drawings, and delta manifests",
                        )
                        .clicked()
                        && let (Some(out), Some(s)) = (all_out.clone(), stem)
                    {
                        dialog.start_export_all_variants(
                            ui.ctx(),
                            engine.document().clone(),
                            *engine.check_settings(),
                            out,
                            s.to_owned(),
                        );
                    }
                });
            });
        },
    );
    kit::section(
        ui,
        "pcb-production-placement",
        "Pick and place",
        false,
        None,
        |ui| {
            let p = &mut dialog.options.placement;
            let mut origin = match p.origin {
                PlacementOrigin::OutlineLowerLeft => 1,
                _ => 0,
            };
            let origins = [
                (0, "Board origin".to_owned()),
                (1, "Outline lower left".to_owned()),
            ];
            if kit::choice_row(ui, "Origin", &mut origin, &origins) {
                p.origin = if origin == 1 {
                    PlacementOrigin::OutlineLowerLeft
                } else {
                    PlacementOrigin::BoardOrigin
                };
            }
            let rotations = [
                (
                    BottomRotation::ViewedFromTop,
                    "Seen from the top".to_owned(),
                ),
                (
                    BottomRotation::ViewedFromBottom,
                    "Seen from below".to_owned(),
                ),
            ];
            kit::choice_row(ui, "Bottom", &mut p.bottom, &rotations);
            kit::check_row(ui, "Mirror bottom X", &mut p.mirror_bottom_x);
            kit::hint(ui, "Angles turn counter-clockwise from 0° as drawn", "");
        },
    );
    if let Some(panel_op) = panelization_section(dialog, ui, engine, stem) {
        op = Some(panel_op);
    }
    kit::section(ui, "pcb-production-order", "Order PCB", true, None, |ui| {
        if kit::action_row(
            ui,
            "Order PCB…",
            "Check compatibility and upload a verified fabrication ZIP directly to AISLER, PCBWay, or OSH Park",
        ) {
            dialog.open_order_pcb(ui.ctx(), engine.project());
        }
    });
    kit::section(
        ui,
        "pcb-production-firmware",
        "Firmware",
        true,
        None,
        |ui| {
            if kit::action_row(
                ui,
                "Firmware pinmap…",
                "Preview and export C header, Rust, or Zephyr Devicetree pin configuration",
            ) {
                dialog.firmware_requested = true;
            }
        },
    );
    // P2-7: Bottom breathing room so the FIRMWARE section is never clipped at the scroll edge.
    ui.add_space(Tokens::get().space_12);
    if let Some(written) = &dialog.written {
        let output = PathBuf::from(&written.output);
        kit::section(
            ui,
            "pcb-production-written",
            "Written",
            true,
            Some(written.files.len()),
            |ui| {
                kit::list_frame(ui, written.files.len(), usize::MAX, |ui, index| {
                    if let Some(file) = written.files.get(index) {
                        kit::summary_row(
                            ui,
                            &format!("{} · {}", file.name, size_text(file.bytes)),
                            None,
                        );
                    }
                });
                if kit::summary_row(
                    ui,
                    &output.display().to_string(),
                    Some(crate::library_sources::REVEAL),
                ) {
                    crate::library_sources::reveal(&output);
                }
            },
        );
    }
    op
}

/// Collapsible Panelization section inside the Production files dialog.
fn panelization_section(
    dialog: &mut ProductionDialog,
    ui: &mut Ui,
    engine: &Engine,
    stem: Option<&str>,
) -> Option<Operation> {
    let project = engine.project();
    let current_panel = project.production.panel.as_ref();
    dialog.panel.sync_from(current_panel);
    dialog
        .panel
        .mixed
        .poll_board_picker(&mut dialog.panel.error);
    let mut op = None;
    kit::section(
        ui,
        "pcb-production-panelization",
        "Panelization",
        true,
        None,
        |ui| {
            let modes = [
                (PanelMode::Grid, "Single-board grid".to_owned()),
                (PanelMode::Mixed, "Mixed-board panel".to_owned()),
            ];
            kit::choice_row(ui, "Mode", &mut dialog.panel.mode, &modes);
            match dialog.panel.mode {
                PanelMode::Grid => {
                    kit::value_row(ui, "Panel", &panel_summary(current_panel));
                    kit::text_row(ui, "Columns", &mut dialog.panel.cols);
                    kit::text_row(ui, "Rows", &mut dialog.panel.rows);
                    let styles = [
                        (PanelDepanelChoice::VScore, "V-score".to_owned()),
                        (PanelDepanelChoice::MouseBite, "Mouse-bite tabs".to_owned()),
                        (
                            PanelDepanelChoice::Hybrid,
                            "Hybrid (V-score + tabs)".to_owned(),
                        ),
                    ];
                    kit::choice_row(ui, "Breakaway style", &mut dialog.panel.depanel, &styles);
                    kit::text_row(ui, "Rail width (mm)", &mut dialog.panel.rail_mm);
                    if let Some(error) = &dialog.panel.error {
                        kit::refusal_wrapped(ui, error);
                    }
                    let has_panel = current_panel.is_some();
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Suggest panel", Button::Normal)
                            .on_hover_text(
                                "Automatically suggest a manufacturable panel for this board",
                            )
                            .clicked()
                        {
                            match panel_suggest::suggest(project, &PanelSuggestRequest::default()) {
                                Ok(suggestion) => {
                                    dialog.panel.error = None;
                                    dialog.panel.sync_from(Some(&suggestion.spec));
                                    op = Some(Operation::Fabrication(
                                        FabricationCommand::PanelSet {
                                            panel: suggestion.spec,
                                        },
                                    ));
                                }
                                Err(err) => {
                                    dialog.panel.error = Some(refusal::shown_error(&err));
                                }
                            }
                        }
                        if kit::primary(ui, "Apply panel", true)
                            .on_hover_text("Apply the panel grid, breakaway style, and rail width")
                            .clicked()
                        {
                            match build_panel_spec(
                                project,
                                &dialog.panel.cols,
                                &dialog.panel.rows,
                                dialog.panel.depanel,
                                &dialog.panel.rail_mm,
                            ) {
                                Ok(spec) => {
                                    dialog.panel.error = None;
                                    dialog.panel.sync_from(Some(&spec));
                                    op = Some(Operation::Fabrication(
                                        FabricationCommand::PanelSet { panel: spec },
                                    ));
                                }
                                Err(err) => {
                                    dialog.panel.error = Some(err);
                                }
                            }
                        }
                        ui.add_enabled_ui(has_panel, |ui| {
                            if ui_kit::button(ui, "Clear panel", Button::Normal)
                                .on_hover_text("Return to single-board fabrication output")
                                .clicked()
                            {
                                dialog.panel.error = None;
                                op =
                                    Some(Operation::Fabrication(FabricationCommand::PanelClear {}));
                            }
                        });
                    });
                }
                PanelMode::Mixed => {
                    mixed_panel_body(dialog, ui, engine, stem);
                }
            }
        },
    );
    op
}

/// Mixed-board panelization controls, live suggestion preview, and atomic staged export.
fn mixed_panel_body(
    dialog: &mut ProductionDialog,
    ui: &mut Ui,
    engine: &Engine,
    stem: Option<&str>,
) {
    let current_project = engine.project();
    let board_name = if current_project.name.trim().is_empty() {
        "Current board"
    } else {
        current_project.name.as_str()
    };
    kit::value_row(
        ui,
        "Board 1",
        &format!("{} · {board_name}", dialog.panel.mixed.this_board_prefix),
    );
    kit::text_row(
        ui,
        "Board 1 count",
        &mut dialog.panel.mixed.this_board_count,
    );

    let mut remove_idx: Option<usize> = None;
    for (idx, entry) in dialog.panel.mixed.extra_boards.iter_mut().enumerate() {
        let label = format!("Board {}", idx + 2);
        kit::row(ui, &label, |ui| {
            if kit::summary_row(
                ui,
                &format!("{} · {}", entry.prefix, entry.title),
                Some("Remove"),
            ) {
                remove_idx = Some(idx);
            }
        });
        kit::text_row(ui, &format!("{} count", entry.prefix), &mut entry.count);
    }
    if let Some(idx) = remove_idx {
        dialog.panel.mixed.extra_boards.remove(idx);
        dialog.panel.mixed.plan = None;
        dialog.panel.mixed.plan_staleness_key = None;
        dialog.panel.mixed.cached_staleness = None;
    }

    kit::row(ui, "Add board", |ui| {
        kit::text_field(
            ui,
            "mixed-panel-add-path",
            &mut dialog.panel.mixed.add_path_input,
            "Path to .sparksmith board",
            false,
        );
    });
    kit::actions(ui, |ui| {
        if ui_kit::button(ui, "Add path", Button::Normal).clicked() {
            let trimmed = dialog.panel.mixed.add_path_input.trim().to_owned();
            if trimmed.is_empty() {
                dialog.panel.error = Some("Enter a .sparksmith file path or browse to add".into());
            } else {
                match dialog
                    .panel
                    .mixed
                    .add_board_from_path(PathBuf::from(&trimmed))
                {
                    Ok(()) => {
                        dialog.panel.error = None;
                        dialog.panel.mixed.add_path_input.clear();
                    }
                    Err(e) => dialog.panel.error = Some(e),
                }
            }
        }
        if ui_kit::button(ui, "Browse .sparksmith…", Button::Normal).clicked() {
            dialog.panel.mixed.start_pick_board(ui.ctx());
        }
    });

    let prefs = [
        (MixedDepanelChoice::Auto, "Auto".to_owned()),
        (MixedDepanelChoice::VScore, "V-Score".to_owned()),
        (MixedDepanelChoice::MouseBite, "Mouse-Bite".to_owned()),
        (MixedDepanelChoice::Hybrid, "Hybrid".to_owned()),
    ];
    kit::choice_row(ui, "Depanelization", &mut dialog.panel.mixed.prefer, &prefs);
    kit::text_row(ui, "Rail width (mm)", &mut dialog.panel.rail_mm);
    kit::text_row(ui, "Max panel X (mm)", &mut dialog.panel.mixed.max_x_mm);
    kit::text_row(ui, "Max panel Y (mm)", &mut dialog.panel.mixed.max_y_mm);

    if let Some(error) = &dialog.panel.error {
        kit::refusal_wrapped(ui, error);
    }

    let plan_stale = mixed_panel_plan_is_stale_cached(dialog, engine);
    if plan_stale {
        kit::warning_row(
            ui,
            "Mixed-panel inputs or board revision changed since the last suggestion. Run Suggest mixed panel again before exporting.",
        );
    }
    if dialog.panel.mixed.busy_suggesting() {
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(Tokens::get().font_small));
            kit::note(ui, "Packing mixed panel…");
        });
    }

    if let Some(plan) = &dialog.panel.mixed.plan {
        let s = &plan.suggestion;
        let util_pct = f64::from(s.utilization_ppm) / 10_000.0;
        kit::value_row(
            ui,
            "Panel size",
            &format!(
                "{:.1} × {:.1} mm ({:.1}% util)",
                s.panel_width_nm.to_mm_f64(),
                s.panel_height_nm.to_mm_f64(),
                util_pct,
            ),
        );
        kit::value_row(
            ui,
            "Boards",
            &format!("{} distinct · {} slots", s.distinct_boards, s.unit_count),
        );
        kit::value_row(
            ui,
            "Depanel summary",
            &format!(
                "{} V-score · {} routed slots · {} mouse-bites",
                s.resolved.vscores.len(),
                s.resolved.routed_slots.len(),
                s.resolved.mouse_bite_holes.len(),
            ),
        );
        kit::value_row(
            ui,
            "Rails & fiducials",
            &format!(
                "{} tooling · {} fiducials · {} checks",
                s.resolved.tooling_holes.len(),
                s.resolved.fiducials.len(),
                s.check_findings.len(),
            ),
        );
        kit::list_frame(ui, s.resolved.slots.len(), 6, |ui, index| {
            if let Some(slot) = s.resolved.slots.get(index) {
                kit::summary_row(
                    ui,
                    &format!(
                        "{} ({}) @ ({:.1}, {:.1}) mm · {}°",
                        slot.label,
                        slot.board_id,
                        slot.origin_mm[0],
                        slot.origin_mm[1],
                        slot.rotation_deg,
                    ),
                    None,
                );
            }
        });
    }

    let mixed_outputs =
        ReleaseCapabilities::for_kind(ReleaseKind::MixedPanel).mask(dialog.options.outputs);
    let mixed_plan_ok = ReleasePlan::resolve(ReleaseKind::MixedPanel, mixed_outputs).is_ok();
    let can_suggest_mixed = !dialog.busy() && !dialog.panel.mixed.busy_suggesting();
    let can_export_mixed = can_suggest_mixed
        && mixed_plan_ok
        && dialog.panel.mixed.plan.is_some()
        && !plan_stale
        && stem.and_then(|s| dialog.mixed_panel_output(s)).is_some();
    kit::actions(ui, |ui| {
        ui.add_enabled_ui(can_suggest_mixed, |ui| {
            if ui_kit::button(ui, "Suggest mixed panel", Button::Primary)
                .on_hover_text("Pack all listed boards onto one shared fabrication panel")
                .clicked()
            {
                dialog.start_mixed_panel_suggest(ui.ctx(), engine);
            }
        });
        ui.add_enabled_ui(can_export_mixed, |ui| {
            if ui_kit::button(ui, "Export mixed panel", Button::Normal)
                .on_hover_text(
                    "Atomically stage, verify, and export merged Gerber X2, Excellon, ODB++ STEP-REPEAT, and unified CPL/BOM",
                )
                .clicked()
                && let Some(s) = stem
                && let Some(out_dir) = dialog.mixed_panel_output(s)
            {
                dialog.start_export_mixed_panel(ui.ctx(), engine, out_dir, s.to_owned());
            }
        });
    });
}

/// Active release kind reflected in the Production dialog's Files section.
fn active_release_kind(
    dialog: &ProductionDialog,
    project: &sparksmith_core::Project,
) -> ReleaseKind {
    if dialog.panel.mode == PanelMode::Mixed {
        ReleaseKind::MixedPanel
    } else if project.production.panel.is_some() {
        ReleaseKind::RegularPanel
    } else {
        ReleaseKind::SingleBoard
    }
}

struct ParsedMixedPanelForm {
    this_board_count: u32,
    extra_counts: Vec<u32>,
    request: MixedPanelSuggestRequest,
}

fn parse_mixed_panel_form(dialog: &ProductionDialog) -> Result<ParsedMixedPanelForm, String> {
    let parse_count = |raw: &str, label: &str| -> Result<u32, String> {
        let n: u32 = raw
            .trim()
            .parse()
            .map_err(|_| format!("{label} count must be a positive integer"))?;
        if n == 0 || n > 64 {
            return Err(format!("{label} count must be between 1 and 64"));
        }
        Ok(n)
    };
    let parse_mm = |raw: &str, label: &str, allow_zero: bool| -> Result<Nm, String> {
        let v: f64 = raw
            .trim()
            .parse()
            .map_err(|_| format!("{label} must be a finite number in mm"))?;
        let min = if allow_zero { 0.0 } else { 1.0 };
        if !v.is_finite() || v < min || v > 1000.0 {
            return Err(format!("{label} must be between {min} and 1000 mm"));
        }
        Nm::from_mm_f64_rounded(v).map_err(|e| refusal::shown_error(&e))
    };

    let rail_nm = parse_mm(&dialog.panel.rail_mm, "Rail width", true)?;
    let max_x_nm = parse_mm(&dialog.panel.mixed.max_x_mm, "Max panel X", false)?;
    let max_y_nm = parse_mm(&dialog.panel.mixed.max_y_mm, "Max panel Y", false)?;

    let this_board_count = parse_count(&dialog.panel.mixed.this_board_count, "Board 1")?;
    let mut extra_counts = Vec::with_capacity(dialog.panel.mixed.extra_boards.len());
    for entry in &dialog.panel.mixed.extra_boards {
        extra_counts.push(parse_count(&entry.count, &entry.prefix)?);
    }

    let request = MixedPanelSuggestRequest {
        max_panel_x_nm: Some(max_x_nm),
        max_panel_y_nm: Some(max_y_nm),
        rail_width_nm: Some(rail_nm),
        prefer_method: dialog.panel.mixed.prefer.preference(),
        ..Default::default()
    };
    Ok(ParsedMixedPanelForm {
        this_board_count,
        extra_counts,
        request,
    })
}

/// Compute a cheap staleness key from engine opening/revision, extra board
/// revisions, and mixed-panel form inputs (zero JSON serialization).
pub(super) fn mixed_panel_staleness_key(
    dialog: &ProductionDialog,
    engine: &Engine,
) -> MixedPanelStalenessKey {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    dialog.panel.mixed.this_board_prefix.hash(&mut hasher);
    dialog.panel.mixed.this_board_count.hash(&mut hasher);
    dialog.panel.rail_mm.hash(&mut hasher);
    dialog.panel.mixed.max_x_mm.hash(&mut hasher);
    dialog.panel.mixed.max_y_mm.hash(&mut hasher);
    (dialog.panel.mixed.prefer as u8).hash(&mut hasher);
    let mut extra_board_revisions = Vec::with_capacity(dialog.panel.mixed.extra_boards.len());
    for entry in &dialog.panel.mixed.extra_boards {
        entry.id.hash(&mut hasher);
        entry.prefix.hash(&mut hasher);
        entry.count.hash(&mut hasher);
        extra_board_revisions.push((entry.id.clone(), entry.prefix.clone(), entry.revision));
    }
    MixedPanelStalenessKey {
        active_opening: engine.opening(),
        active_content_revision: engine.content_revision(),
        extra_board_revisions,
        form_hash: hasher.finish(),
    }
}

/// Cached UI-frame staleness check (`D9`): idle redraws hit the cheap
/// [`MixedPanelStalenessKey`] cache and perform zero JSON serialization.
pub(super) fn mixed_panel_plan_is_stale_cached(
    dialog: &mut ProductionDialog,
    engine: &Engine,
) -> bool {
    let Some(plan_fp) = dialog
        .panel
        .mixed
        .plan
        .as_ref()
        .map(|p| p.input_fingerprint.clone())
    else {
        return false;
    };
    let key = mixed_panel_staleness_key(dialog, engine);
    if dialog.panel.mixed.plan_staleness_key.as_ref() == Some(&key) {
        return false;
    }
    if let Some((cached_key, cached_fp, cached_stale)) = &dialog.panel.mixed.cached_staleness
        && *cached_key == key
        && *cached_fp == plan_fp
    {
        return *cached_stale;
    }
    #[cfg(test)]
    {
        dialog.panel.mixed.fingerprint_eval_count += 1;
    }
    let stale = mixed_panel_plan_is_stale(dialog, engine.project(), &engine.document().drafts);
    dialog.panel.mixed.cached_staleness = Some((key, plan_fp, stale));
    stale
}

fn build_mixed_panel_request_and_boards<'a>(
    dialog: &'a ProductionDialog,
    current_project: &'a sparksmith_core::Project,
    current_drafts: &'a Drafts,
) -> Result<(Vec<MixedPanelBoard<'a>>, MixedPanelSuggestRequest), String> {
    let parsed = parse_mixed_panel_form(dialog)?;
    let mut boards: Vec<MixedPanelBoard<'a>> = vec![MixedPanelBoard {
        id: dialog.panel.mixed.this_board_prefix.as_str(),
        prefix: dialog.panel.mixed.this_board_prefix.as_str(),
        title: Some(current_project.name.as_str()),
        project_path: None,
        project: current_project,
        drafts: current_drafts,
        count: parsed.this_board_count,
    }];
    for (entry, count) in dialog
        .panel
        .mixed
        .extra_boards
        .iter()
        .zip(parsed.extra_counts)
    {
        boards.push(MixedPanelBoard {
            id: entry.id.as_str(),
            prefix: entry.prefix.as_str(),
            title: Some(entry.title.as_str()),
            project_path: entry.path.to_str(),
            project: &entry.project,
            drafts: &entry.drafts,
            count,
        });
    }
    Ok((boards, parsed.request))
}

/// Whether the stored [`MixedPanelPlan`] no longer matches the current board
/// contents, copy counts, extra boards, depanel preference, rail width, or
/// panel limits (`M2`).
pub(super) fn mixed_panel_plan_is_stale(
    dialog: &ProductionDialog,
    current_project: &sparksmith_core::Project,
    current_drafts: &Drafts,
) -> bool {
    let Some(plan) = &dialog.panel.mixed.plan else {
        return false;
    };
    let Ok((boards, request)) =
        build_mixed_panel_request_and_boards(dialog, current_project, current_drafts)
    else {
        return true;
    };
    let Ok(actual) = mixed_panel_input_fingerprint(&boards, &request) else {
        return true;
    };
    actual != plan.input_fingerprint
}

/// Compute a revision-bound [`MixedPanelPlan`] via [`plan_mixed_panel`].
#[cfg(test)]
pub(super) fn run_mixed_panel_suggest(
    dialog: &ProductionDialog,
    current_project: &sparksmith_core::Project,
    current_drafts: &Drafts,
) -> Result<MixedPanelPlan, String> {
    let (boards, request) =
        build_mixed_panel_request_and_boards(dialog, current_project, current_drafts)?;
    plan_mixed_panel(&boards, &request).map_err(|e| format!("{e}"))
}

/// Atomically stage, preflight-check, readback-verify, and publish the previewed
/// mixed-board panel into `out_dir` via [`export_mixed_panel_staged`].
#[cfg(test)]
pub(super) fn export_mixed_panel_to_dir(
    dialog: &ProductionDialog,
    engine: &Engine,
    out_dir: &std::path::Path,
    stem: &str,
) -> Result<ExportReport, String> {
    if mixed_panel_plan_is_stale(dialog, engine.project(), &engine.document().drafts) {
        return Err(
            "Mixed-panel inputs or board revision changed; run Suggest mixed panel again before exporting."
                .into(),
        );
    }
    let plan = dialog
        .panel
        .mixed
        .plan
        .as_ref()
        .ok_or_else(|| "Run Suggest mixed panel first".to_owned())?;
    let (boards, _request) =
        build_mixed_panel_request_and_boards(dialog, engine.project(), &engine.document().drafts)?;
    let profile = dialog.profile()?;
    let effective_outputs =
        ReleaseCapabilities::for_kind(ReleaseKind::MixedPanel).mask(dialog.options.outputs);
    ReleasePlan::resolve(ReleaseKind::MixedPanel, effective_outputs)
        .map_err(|e| refusal::shown_error(&e))?;
    let opts = FabricationOptions {
        base_name: Some(stem.to_owned()),
        creation_date: dialog.options.creation_date.clone().or_else(export_date),
        outputs: effective_outputs,
        ..dialog.options.clone()
    };
    let req = MixedPanelExportRequest {
        output: out_dir.to_path_buf(),
        zip: dialog.format == Format::Zip,
        stem: stem.to_owned(),
        profile,
        options: opts,
        boards: &boards,
        plan,
    };
    let result = export_mixed_panel_staged(&req, engine.check_settings(), &mut |_| {
        ControlFlow::Continue(())
    })
    .map_err(|e| format!("{e}"))?;
    Ok(result.report)
}

// ---------------------------------------------------------------------------
// Desktop "Order PCB…" Direct Workstation → Fab Ordering Dialog
// ---------------------------------------------------------------------------

pub(super) fn order_dialog_id() -> egui::Id {
    egui::Id::unique("pcb-order-dialog")
}

enum OrderUploadEvent {
    Progress { text: String, percent: Option<u8> },
    Done(Result<FabOrderReceipt, String>),
}

/// State for the floating "Order PCB…" window (AISLER / PCBWay / OSH Park).
pub(super) struct OrderPcbDialog {
    pub(super) manifest: FabProvidersManifest,
    manifest_rx: Option<Receiver<FabProvidersManifest>>,
    pub(super) selected_provider: FabProviderId,
    /// Cached compatibility gate evaluation for `(report_key, provider, profile_count)`.
    gate_cache: Option<(ReportKey, FabProviderId, usize, FabProfileGateReport)>,
    /// Saved AISLER project ID loaded from project extensions or local fab-order store.
    pub(super) saved_aisler_project_id: Option<String>,
    aisler_loaded_for: Option<String>,
    /// When true, ignores `saved_aisler_project_id` and creates a fresh AISLER project.
    pub(super) force_new_project: bool,
    /// Active background packaging + upload job.
    uploading: Option<Receiver<OrderUploadEvent>>,
    cancel: Arc<AtomicBool>,
    pub(super) progress_text: Option<String>,
    pub(super) progress_pct: Option<u8>,
    pub(super) receipt: Option<FabOrderReceipt>,
    pub(super) error: Option<String>,
}

impl OrderPcbDialog {
    pub(super) fn new(ctx: &egui::Context, project: &sparksmith_core::Project) -> Self {
        let manifest = FabProvidersManifest::builtin_defaults();
        let selected_provider = manifest
            .providers
            .iter()
            .find(|p| p.enabled && p.supports_direct_upload)
            .map_or(FabProviderId::Aisler, |p| p.id);
        let manifest_rx = spawn_manifest_fetch(ctx);
        let mut dialog = Self {
            manifest,
            manifest_rx,
            selected_provider,
            gate_cache: None,
            saved_aisler_project_id: None,
            aisler_loaded_for: None,
            force_new_project: false,
            uploading: None,
            cancel: Arc::new(AtomicBool::new(false)),
            progress_text: None,
            progress_pct: None,
            receipt: None,
            error: None,
        };
        dialog.refresh_aisler_id(None, project);
        dialog
    }

    fn selected_config(&self) -> Option<&FabProviderConfig> {
        self.manifest
            .providers
            .iter()
            .find(|p| p.id == self.selected_provider && p.enabled && p.supports_direct_upload)
    }

    fn enabled_providers(&self) -> Vec<(FabProviderId, String)> {
        self.manifest
            .providers
            .iter()
            .filter(|p| p.enabled && p.supports_direct_upload)
            .map(|p| (p.id, format!("{} ({})", p.name, p.region)))
            .collect()
    }

    fn refresh_aisler_id(
        &mut self,
        project_path: Option<&std::path::Path>,
        project: &sparksmith_core::Project,
    ) {
        let key = fab_order_project_key(project_path, project);
        if self.aisler_loaded_for.as_deref() == Some(key.as_str()) {
            return;
        }
        self.aisler_loaded_for = Some(key.clone());
        self.saved_aisler_project_id = load_saved_aisler_project_id(project_path, &key);
    }

    fn poll_manifest(&mut self) {
        let Some(rx) = &self.manifest_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(fresh) => {
                self.manifest_rx = None;
                self.manifest = fresh;
                if self.selected_config().is_none()
                    && let Some(first) = self
                        .manifest
                        .providers
                        .iter()
                        .find(|p| p.enabled && p.supports_direct_upload)
                {
                    self.selected_provider = first.id;
                    self.gate_cache = None;
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.manifest_rx = None;
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    fn poll_upload(
        &mut self,
        ctx: &egui::Context,
        project_path: Option<&std::path::Path>,
        project: &sparksmith_core::Project,
    ) {
        let Some(rx) = &self.uploading else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(OrderUploadEvent::Progress { text, percent }) => {
                    self.progress_text = Some(text);
                    self.progress_pct = percent;
                }
                Ok(OrderUploadEvent::Done(result)) => {
                    self.uploading = None;
                    self.progress_text = None;
                    self.progress_pct = None;
                    match result {
                        Ok(receipt) => {
                            self.error = None;
                            if let Some(pid) = receipt.aisler_project_id.as_deref() {
                                let key = fab_order_project_key(project_path, project);
                                let _ = save_aisler_project_id(&key, pid);
                                self.saved_aisler_project_id = Some(pid.to_owned());
                                self.force_new_project = false;
                            }
                            if validate_provider_url(receipt.provider, &receipt.checkout_url)
                                .is_ok()
                            {
                                let _ =
                                    crate::online_library::open_in_browser(&receipt.checkout_url);
                            }
                            toast::post(
                                ctx,
                                Level::Ok,
                                format!("Uploaded verified package to {}", receipt.provider),
                                Vec::new(),
                            );
                            self.receipt = Some(receipt);
                        }
                        Err(err) => {
                            self.error = Some(err);
                        }
                    }
                    break;
                }
                Err(TryRecvError::Disconnected) => {
                    self.uploading = None;
                    self.progress_text = None;
                    self.progress_pct = None;
                    self.error = Some("Fab upload stopped unexpectedly".into());
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
    }

    fn gate_report<'a>(
        &'a mut self,
        engine: &Engine,
        fabricator_id: &str,
        profiles: &[RuleProfile],
    ) -> &'a FabProfileGateReport {
        let key = engine.report_key();
        let needs_recompute = match &self.gate_cache {
            Some((k, prov, count, _)) => {
                *k != key || *prov != self.selected_provider || *count != profiles.len()
            }
            None => true,
        };
        if needs_recompute {
            let report = check_fab_profile_compatibility(engine.project(), fabricator_id, profiles);
            self.gate_cache = Some((key, self.selected_provider, profiles.len(), report));
        }
        // `gate_cache` was just populated above.
        match &self.gate_cache {
            Some((_, _, _, report)) => report,
            None => {
                // Fallback cannot occur because we populate `gate_cache` immediately above.
                static EMPTY: std::sync::OnceLock<FabProfileGateReport> =
                    std::sync::OnceLock::new();
                EMPTY.get_or_init(|| FabProfileGateReport {
                    fabricator_id: String::new(),
                    layer_count: 0,
                    matched_profile_id: None,
                    matched_profile_name: None,
                    active_profile_matches_fab: false,
                    status: FabGateStatus::NoMatchingProfile,
                    violations: Vec::new(),
                    warnings: Vec::new(),
                })
            }
        }
    }

    fn start_upload(
        &mut self,
        ctx: &egui::Context,
        cfg: FabProviderConfig,
        project: sparksmith_core::Project,
        board_name: String,
    ) {
        if self.uploading.is_some() {
            return;
        }
        self.error = None;
        self.receipt = None;
        self.progress_text = Some(format!("Building and verifying {} package…", cfg.name));
        self.progress_pct = Some(2);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        let existing_aisler_id = self.saved_aisler_project_id.clone();
        let force_new = self.force_new_project;
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();

        let spawned = std::thread::Builder::new()
            .name("sparksmith-fab-order".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let outcome = (|| -> Result<FabOrderReceipt, String> {
                    if cancel.load(Ordering::Acquire) {
                        return Err("Order cancelled".into());
                    }
                    let package = build_verified_fab_zip(&project, cfg.id, &board_name)
                        .map_err(|e| e.to_string())?;
                    if cancel.load(Ordering::Acquire) {
                        return Err("Order cancelled".into());
                    }
                    let opts = FabUploadOptions {
                        force_new_project: force_new,
                        ..FabUploadOptions::default()
                    };
                    let mut on_progress = |text: &str, percent: Option<u8>| {
                        let _ = tx.send(OrderUploadEvent::Progress {
                            text: text.to_owned(),
                            percent,
                        });
                        repaint.request_repaint();
                    };
                    upload_fab_order(
                        &cfg,
                        &package,
                        existing_aisler_id.as_deref(),
                        &opts,
                        Some(&cancel),
                        &mut on_progress,
                    )
                    .map_err(|e| e.to_string())
                })();
                let _ = tx.send(OrderUploadEvent::Done(outcome));
                repaint.request_repaint();
            }));
        match spawned {
            Ok(_) => self.uploading = Some(rx),
            Err(err) => {
                self.progress_text = None;
                self.progress_pct = None;
                self.error = Some(format!("Could not start upload worker: {err}"));
            }
        }
    }

    fn cancel_upload(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}

fn effective_hub_base() -> String {
    let configured = sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .and_then(|dirs| {
            sparksmith_io::settings::read_settings(&dirs.config.join("settings.json")).ok()
        })
        .and_then(|s| s.registries.into_iter().next().map(|r| r.url))
        .unwrap_or_default();
    sparksmith_io::settings::effective_registry_url(&configured)
}

fn spawn_manifest_fetch(ctx: &egui::Context) -> Option<Receiver<FabProvidersManifest>> {
    let hub_base = effective_hub_base();
    let (tx, rx) = std::sync::mpsc::channel();
    let repaint = ctx.clone();
    std::thread::Builder::new()
        .name("sparksmith-fab-manifest".into())
        .spawn(move || {
            let manifest = fetch_fab_providers_manifest(Some(&hub_base));
            let _ = tx.send(manifest);
            repaint.request_repaint();
        })
        .ok()?;
    Some(rx)
}

fn fab_order_project_key(
    project_path: Option<&std::path::Path>,
    project: &sparksmith_core::Project,
) -> String {
    if let Some(path) = project_path {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        return format!("path:{}", canonical.display());
    }
    if let Some(board_id) = project.production.board_id.as_deref() {
        return format!("board:{board_id}");
    }
    format!("name:{}", project.name)
}

fn fab_order_store_path() -> Option<PathBuf> {
    let dirs = sparksmith_io::settings::UserDirs::from_env().ok()?;
    Some(dirs.config.join("fab-orders.json"))
}

fn load_saved_aisler_project_id(
    project_path: Option<&std::path::Path>,
    key: &str,
) -> Option<String> {
    if let Some(path) = project_path
        && let Ok(Some(pid)) = read_project_aisler_id(path)
    {
        return Some(pid);
    }
    let store_path = fab_order_store_path()?;
    let bytes = std::fs::read(store_path).ok()?;
    let map: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, serde_json::Value>,
    > = serde_json::from_slice(&bytes).ok()?;
    map.get(key).and_then(get_aisler_project_id)
}

fn save_aisler_project_id(key: &str, project_id: &str) -> Result<(), String> {
    let Some(store_path) = fab_order_store_path() else {
        return Ok(());
    };
    let mut store: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, serde_json::Value>,
    > = std::fs::read(&store_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let entry = store.entry(key.to_owned()).or_default();
    set_aisler_project_id(entry, project_id)?;
    let bytes = serde_json::to_vec_pretty(&store).map_err(|e| e.to_string())?;
    sparksmith_io::persistence::atomic_write(&store_path, &bytes).map_err(|e| e.to_string())
}

/// Clean up fabricator surcharge copy (`P2-9`), extract any parenthetical
/// `https://…` capabilities URL into a clickable link, and paint a top-aligned
/// warning icon beside wrapped prose.
fn render_order_warning_row(ui: &mut egui::Ui, provider_name: &str, raw: &str) {
    let (body, url) = parse_order_warning(raw);
    let t = Tokens::get();
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = t.space_6;
        let (icon_rect, _) = ui.allocate_exact_size(
            egui::vec2(t.font_label, t.font_label + 2.0),
            egui::Sense::hover(),
        );
        // Top-align the unified warning icon with the first line of text.
        crate::kit::severity_glyph(
            ui.painter(),
            icon_rect.center(),
            t.font_label,
            crate::kit::severity::Level::Warning,
        );
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = t.space_2;
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&body)
                        .size(t.font_small)
                        .color(t.warning),
                )
                .wrap(),
            );
            if let Some(href) = url {
                let link_label = format!("{provider_name} capabilities ↗");
                if ui_kit::button(ui, &link_label, Button::Small)
                    .on_hover_text(&href)
                    .clicked()
                {
                    let _ = crate::online_library::open_in_browser(&href);
                }
            }
        });
    });
}

/// Strip raw parenthetical URLs (returning the URL separately) and soften stiff
/// surcharge wording (`"No amount is published."`).
fn parse_order_warning(raw: &str) -> (String, Option<String>) {
    let mut url: Option<String> = None;
    let mut cleaned = raw.to_owned();
    if let Some(start) = cleaned.find("(https://")
        && let Some(end_rel) = cleaned[start..].find(')')
    {
        let end = start + end_rel;
        let extracted = cleaned[start + 1..end].trim().to_owned();
        if !extracted.is_empty() {
            url = Some(extracted);
            cleaned.replace_range(start..=end, "");
        }
    }
    cleaned = cleaned.replace(
        "No amount is published.",
        "Additional surcharge may apply — confirm pricing at checkout.",
    );
    let collapsed = cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" .", ".");
    (collapsed, url)
}

fn fab_gate_status_label(status: FabGateStatus) -> &'static str {
    match status {
        FabGateStatus::Compatible => "Compatible — ready to order",
        FabGateStatus::CompatibleWithWarnings => "Compatible (with warnings)",
        FabGateStatus::Incompatible => "Incompatible — action required",
        FabGateStatus::NoMatchingProfile => "No matching profile for this layer count",
    }
}

impl ProductionDialog {
    pub(super) fn open_order_pcb(
        &mut self,
        ctx: &egui::Context,
        project: &sparksmith_core::Project,
    ) {
        if self.order_pcb.is_none() {
            self.order_pcb = Some(OrderPcbDialog::new(ctx, project));
        }
    }

    pub(super) fn show_order_window(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        project_path: Option<&std::path::Path>,
        stem: Option<&str>,
    ) -> Option<Operation> {
        let mut order = self.order_pcb.take()?;
        order.poll_manifest();
        order.refresh_aisler_id(project_path, engine.project());
        order.poll_upload(ctx, project_path, engine.project());

        let mut op: Option<Operation> = None;
        let mut close_clicked = false;
        let profiles = &self.user_profiles;

        // Subtle modal backdrop scrim behind the Order PCB dialog.
        {
            let scrim = if sparksmith_ui::theme::is_dark() {
                egui::Color32::from_black_alpha(96)
            } else {
                egui::Color32::from_black_alpha(44)
            };
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Middle,
                egui::Id::unique("order-pcb-backdrop-scrim"),
            ))
            .rect_filled(ctx.content_rect(), 0.0, scrim);
        }
        let closed = ui_kit::Window::new(order_dialog_id(), "export", "Order PCB")
            .cards(2.0)
            .show_body(ctx, |ui| {
                kit::form(ui, |ui| {
                    let choices = order.enabled_providers();
                    if choices.is_empty() {
                        kit::refusal_wrapped(
                            ui,
                            "No enabled direct-upload fabricator providers are available.",
                        );
                    } else {
                        let mut picked = order.selected_provider;
                        if kit::choice_row(ui, "Fabricator", &mut picked, &choices)
                            && picked != order.selected_provider
                        {
                            order.selected_provider = picked;
                            order.gate_cache = None;
                            order.error = None;
                            order.receipt = None;
                        }
                    }

                    if let Some(cfg) = order.selected_config().cloned() {
                        kit::note(
                            ui,
                            &format!(
                                "Uploads your verified fabrication ZIP directly from your computer to {} — Sparksmith servers never see your design files.",
                                cfg.name
                            ),
                        );

                        let report = order
                            .gate_report(engine, &cfg.fabricator_id, profiles)
                            .clone();

                        kit::section(
                            ui,
                            "pcb-order-compatibility",
                            "Compatibility check",
                            true,
                            None,
                            |ui| {
                                kit::value_row(
                                    ui,
                                    "Status",
                                    fab_gate_status_label(report.status),
                                );
                                if let Some(name) = &report.matched_profile_name {
                                    kit::value_row(ui, "Target profile", name);
                                }
                                for v in &report.violations {
                                    let text = match &v.detail {
                                        Some(detail) => format!("{} — {detail}", v.message),
                                        None => v.message.clone(),
                                    };
                                    kit::refusal_wrapped(ui, &text);
                                }
                                for w in &report.warnings {
                                    render_order_warning_row(ui, &cfg.name, &w.message);
                                }
                                if report.status == FabGateStatus::Incompatible
                                    && let Some(profile_id) = &report.matched_profile_id
                                    && let Some(profile) =
                                        profiles.iter().find(|p| p.id == *profile_id)
                                {
                                    let label = format!("Switch to {} profile to fix", cfg.name);
                                    kit::actions(ui, |ui| {
                                        if ui_kit::button(ui, &label, Button::Normal).clicked() {
                                            match sparksmith_core::fabrication::snapshot::switch(
                                                engine.project(),
                                                profile,
                                            ) {
                                                Ok(rules_cmd) => {
                                                    op = Some(Operation::Rules(rules_cmd));
                                                    self.pick = Pick::Board;
                                                    self.waiving = Waiving::default();
                                                    order.gate_cache = None;
                                                    order.error = None;
                                                }
                                                Err(err) => {
                                                    order.error = Some(refusal::shown_error(&err));
                                                }
                                            }
                                        }
                                    });
                                }
                            },
                        );

                        if cfg.id == FabProviderId::Aisler
                            && let Some(saved_id) = order.saved_aisler_project_id.clone()
                        {
                            kit::value_row(ui, "AISLER project", &saved_id);
                            kit::check_row(
                                ui,
                                "Start new AISLER project",
                                &mut order.force_new_project,
                            );
                        }

                        if let Some(progress_text) = &order.progress_text {
                            kit::note(ui, progress_text);
                            if let Some(pct) = order.progress_pct {
                                ui.add(
                                    egui::ProgressBar::new(f32::from(pct) / 100.0)
                                        .show_percentage(),
                                );
                            } else {
                                ui.add(egui::Spinner::new().size(Tokens::get().font_small));
                            }
                        }

                        if let Some(err) = &order.error {
                            kit::refusal_wrapped(ui, err);
                        }

                        if let Some(receipt) = &order.receipt {
                            kit::value_row(ui, "Checkout", &receipt.checkout_url);
                            kit::actions(ui, |ui| {
                                if ui_kit::button(ui, "Open in browser", Button::Normal).clicked()
                                    && validate_provider_url(
                                        receipt.provider,
                                        &receipt.checkout_url,
                                    )
                                    .is_ok()
                                {
                                    let _ = crate::online_library::open_in_browser(
                                        &receipt.checkout_url,
                                    );
                                }
                            });
                        }

                        let busy = order.uploading.is_some();
                        let can_order = report.is_orderable() && !busy;
                        let order_label = format!("Order at {}", cfg.name);
                        kit::actions(ui, |ui| {
                            if busy {
                                if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                    order.cancel_upload();
                                }
                            } else {
                                if kit::primary(ui, &order_label, can_order)
                                    .on_disabled_hover_text(
                                        "Resolve compatibility violations before ordering",
                                    )
                                    .clicked()
                                {
                                    let board_name = stem
                                        .map(str::to_owned)
                                        .filter(|s| !s.trim().is_empty())
                                        .unwrap_or_else(|| engine.project().name.clone());
                                    order.start_upload(
                                        ctx,
                                        cfg.clone(),
                                        engine.project().clone(),
                                        board_name,
                                    );
                                }
                                if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                                    close_clicked = true;
                                }
                            }
                        });
                    }
                });
            });

        if closed || close_clicked {
            order.cancel_upload();
        } else {
            self.order_pcb = Some(order);
        }
        op
    }
}

/// Where the reason form opens: under a finding's row (its key) or a
/// group's header (its code).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum At {
    Row(String),
    Group(String),
}

/// The production check's waiving: ticked findings, the reason being
/// typed and where its form shows, and how the groups are shown.
#[derive(Default)]
pub(super) struct Waiving {
    /// Ticked finding keys.
    pub(super) ticked: BTreeSet<String>,
    /// Where the reason form is; `None` while it is closed.
    pub(super) at: Option<At>,
    pub(super) reason: String,
    /// The last row ticked, for a Shift-click run.
    last: Option<String>,
    /// Groups unfolded, and groups showing all their rows.
    pub(super) open: BTreeSet<String>,
    all: BTreeSet<String>,
    /// Focus the reason and scroll the form into view when next drawn.
    reveal: bool,
}

impl Waiving {
    /// Open the form at `at` and bring it into view.
    fn open_at(&mut self, at: At) {
        self.at = Some(at);
        self.reveal = true;
    }

    /// Close the form and drop the ticks; the reason is kept for the next.
    fn close(&mut self) {
        self.ticked.clear();
        self.at = None;
        self.last = None;
        self.reveal = false;
    }
}

/// A finding that can be waived now: an error or warning nobody waived,
/// of a kind core offers a waiver for (never an unrouted connection, copper
/// of two nets that touches or files that would not be the design, never a
/// finding the board needs more of its fab profile for).
fn waivable(item: &PreflightItem) -> bool {
    item.waiver.is_none()
        && matches!(item.severity, Severity::Error | Severity::Warning)
        && item.offers_waiver()
}

/// What the board needs of its fab profile, from the report's findings,
/// and the installed profiles that allow it, each with "Switch to …":
/// one `rules.set_fab_profile` as the production check resolved it, so the
/// board is then made as it was checked. Returns that switch.
fn needs(
    dialog: &mut ProductionDialog,
    ui: &mut Ui,
    engine: &Engine,
    report: &PreflightReport,
) -> Option<Operation> {
    let requirements = sparksmith_core::rules::requirement::tightest(
        report
            .items
            .iter()
            .filter_map(|i| i.needs.as_ref().map(|n| &n.requirement)),
    );
    if requirements.is_empty() {
        return None;
    }
    // The words are core's, for the profile checked under: one line for
    // each rule's tightest need.
    for requirement in &requirements {
        if let Some(need) = report
            .items
            .iter()
            .filter_map(|i| i.needs.as_ref())
            .find(|n| n.requirement == *requirement)
        {
            kit::hint(ui, &need.text, &need_tip(need));
        }
    }
    let Some(suggested) = dialog.current_suggestions(engine).cloned() else {
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(Tokens::get().font_small));
            kit::note(ui, "Checking the installed fab profiles…");
        });
        return None;
    };
    let found = match &suggested.result {
        Err(error) => {
            kit::hint(ui, error, "");
            return None;
        }
        Ok(found) => found,
    };
    if found.suggestions.is_empty() {
        kit::hint(
            ui,
            "No installed fab profile allows this; add one that does",
            "",
        );
        return None;
    }
    let mut picked = None;
    kit::list_frame(ui, found.suggestions.len(), LIST_ROWS, |ui, index| {
        let Some(s) = found.suggestions.get(index) else {
            return;
        };
        let maker = s
            .fabricator_name
            .as_deref()
            .unwrap_or("No fabricator named");
        let switch = crate::fab_suggestions::switch_label(s);
        if kit::summary_row(ui, maker, Some(&switch)) {
            picked = Some(s.id.clone());
        }
    });
    // What a listed profile does not state, with its sources on hover.
    for s in found.suggestions.iter() {
        for unstated in &s.not_stated {
            kit::hint(ui, &unstated.text, &unstated.source);
        }
    }
    let id = picked?;
    match suggested.switch(engine, &id) {
        Ok(operation) => {
            // The board's own rules are now the ones to check.
            dialog.pick = Pick::Board;
            dialog.waiving = Waiving::default();
            Some(operation)
        }
        Err(error) => {
            dialog.refusal = Some(error);
            None
        }
    }
}

/// A need's hover: the profile's limit and where the profile says it
/// comes from.
fn need_tip(need: &sparksmith_core::rules::requirement::Needed) -> String {
    let mut tip = Vec::new();
    if let Some(limit) = &need.limit {
        tip.push(format!("{}: {limit}", need.profile));
    }
    if !need.source.is_empty() {
        tip.push(need.source.clone());
    }
    tip.join("\n")
}

/// The report's findings by code, in report order (most severe first).
fn groups(report: &PreflightReport) -> Vec<(&str, Vec<&PreflightItem>)> {
    let mut out: Vec<(&str, Vec<&PreflightItem>)> = Vec::new();
    for item in &report.items {
        match out.iter_mut().find(|(code, _)| *code == item.code) {
            Some((_, items)) => items.push(item),
            None => out.push((item.code.as_str(), vec![item])),
        }
    }
    out
}

/// One line of the findings list.
enum Entry<'a> {
    /// A group's header, by index.
    Header(usize),
    /// A finding, at an indent level.
    Row(&'a PreflightItem, usize),
    /// "n of m · Show all" of a group.
    More(usize),
    /// The reason form.
    Form,
}

/// The shown lines: a group of one is its row; a larger group is a
/// header, then (unfolded) its rows bounded at [`LIST_ROWS`] with "Show
/// all". The reason form follows the row or header it was opened from, or
/// that row's header while the row is hidden.
fn entries<'a>(waiving: &Waiving, groups: &[(&str, Vec<&'a PreflightItem>)]) -> Vec<Entry<'a>> {
    let mut out = Vec::new();
    let mut placed = false;
    for (g, (code, items)) in groups.iter().enumerate() {
        let here = match &waiving.at {
            Some(At::Group(c)) => c == code,
            Some(At::Row(key)) => items.iter().any(|i| i.key == *key),
            None => false,
        };
        if let [item] = items.as_slice() {
            out.push(Entry::Row(item, 0));
            if here {
                out.push(Entry::Form);
                placed = true;
            }
            continue;
        }
        out.push(Entry::Header(g));
        let open = waiving.open.contains(*code);
        let shown = if waiving.all.contains(*code) {
            items.len()
        } else {
            LIST_ROWS.min(items.len())
        };
        let row_shown = match &waiving.at {
            Some(At::Row(key)) => open && items.iter().take(shown).any(|i| i.key == *key),
            _ => false,
        };
        if here && !row_shown {
            out.push(Entry::Form);
            placed = true;
        }
        if open {
            for item in items.iter().take(shown) {
                out.push(Entry::Row(item, 1));
                if here && row_shown && waiving.at == Some(At::Row(item.key.clone())) {
                    out.push(Entry::Form);
                    placed = true;
                }
            }
            if shown < items.len() {
                out.push(Entry::More(g));
            }
        }
    }
    if !placed && waiving.at.is_some() {
        out.push(Entry::Form);
    }
    out
}

/// What the list's rows asked for this frame.
enum Asked {
    /// A group header's tick box, fold or Waive all….
    Header(usize, PickResponse),
    /// A row's tick box or action.
    Row(String, PickResponse),
    More(usize),
}

/// The findings list; returns a waiver or restore edit.
fn findings(
    dialog: &mut ProductionDialog,
    ui: &mut Ui,
    report: &PreflightReport,
    required: bool,
) -> Option<Operation> {
    let under = dialog.profile().ok().flatten();
    // What the fabricator does not state is accepted only with a reason.
    let required = required
        || report.items.iter().any(|i| {
            dialog.waiving.ticked.contains(&i.key)
                && (i.not_stated.is_some()
                    || sparksmith_core::fabrication::preflight::needs_reason(&i.code))
        });
    let w = &mut dialog.waiving;
    // Keep only ticks of findings that can still be waived.
    let can: BTreeSet<&str> = report
        .items
        .iter()
        .filter(|i| waivable(i))
        .map(|i| i.key.as_str())
        .collect();
    w.ticked.retain(|k| can.contains(k.as_str()));
    if w.ticked.is_empty() {
        w.at = None;
    }
    let groups = groups(report);
    let entries = entries(w, &groups);
    let base = ui.scope_id().with("findings");
    let mut asked = None;
    let mut form = (false, false);
    let count = w.ticked.len();
    let reveal = std::mem::take(&mut w.reveal);
    let (ticked, open, reason) = (&w.ticked, &w.open, &mut w.reason);
    kit::list_frame(ui, entries.len(), usize::MAX, |ui, index| {
        match entries.get(index) {
            Some(Entry::Header(g)) => {
                let Some((code, items)) = groups.get(*g) else {
                    return;
                };
                let can: Vec<&&PreflightItem> = items.iter().filter(|i| waivable(i)).collect();
                let on = can.iter().filter(|i| ticked.contains(&i.key)).count();
                let tick = match (can.len(), on) {
                    (0, _) => None,
                    (_, 0) => Some(Tick::Off),
                    (n, m) if n == m => Some(Tick::All),
                    _ => Some(Tick::Some),
                };
                let level = items
                    .iter()
                    .find(|i| i.waiver.is_none())
                    .map_or(Level::Ok, |i| Level::from(i.severity));
                let title = sparksmith_core::issues::group_title(code);
                let response = kit::pick_row(
                    ui,
                    base.with(("group", *code)),
                    &PickRow {
                        level,
                        title: &title,
                        tip: "",
                        depth: 0,
                        fold: Some(open.contains(*code)),
                        count: Some(items.len()),
                        tick,
                        action: (!can.is_empty()).then_some("Waive all…"),
                    },
                );
                if response != PickResponse::default() {
                    asked = Some(Asked::Header(*g, response));
                }
            }
            Some(Entry::Row(item, depth)) => {
                let tip = row_tip(item);
                let title = row_title(item);
                let (level, tick, action) = if item.waiver.is_some() {
                    (Level::Ok, None, Some("Restore"))
                } else if waivable(item) {
                    let on = ticked.contains(&item.key);
                    (
                        Level::from(item.severity),
                        Some(if on { Tick::All } else { Tick::Off }),
                        Some("Waive…"),
                    )
                } else {
                    (Level::from(item.severity), None, None)
                };
                let response = kit::pick_row(
                    ui,
                    base.with(("row", &item.key)),
                    &PickRow {
                        level,
                        title: &title,
                        tip: &tip,
                        depth: *depth,
                        fold: None,
                        count: None,
                        tick,
                        action,
                    },
                );
                if response != PickResponse::default() {
                    asked = Some(Asked::Row(item.key.clone(), response));
                }
            }
            Some(Entry::More(g)) => {
                if let Some((_, items)) = groups.get(*g) {
                    let shown = LIST_ROWS.min(items.len());
                    if kit::summary_row(
                        ui,
                        &format!("{shown} of {}", items.len()),
                        Some("Show all \u{203a}"),
                    ) {
                        asked = Some(Asked::More(*g));
                    }
                }
            }
            Some(Entry::Form) => form = reason_form(ui, reason, count, reveal, required),
            None => {}
        }
    });
    let mut op = None;
    match asked {
        Some(Asked::Header(g, response)) => {
            if let Some((code, items)) = groups.get(g) {
                let code = (*code).to_owned();
                if response.folded && !w.open.remove(&code) {
                    w.open.insert(code.clone());
                }
                let keys: Vec<&String> = items
                    .iter()
                    .filter(|i| waivable(i))
                    .map(|i| &i.key)
                    .collect();
                let all_on = keys.iter().all(|k| w.ticked.contains(*k));
                if response.ticked && all_on {
                    for key in keys {
                        w.ticked.remove(key);
                    }
                    if w.ticked.is_empty() {
                        w.close();
                    }
                } else if response.ticked || response.action {
                    w.ticked.extend(keys.into_iter().cloned());
                    w.open_at(At::Group(code));
                }
            }
        }
        Some(Asked::Row(key, response)) => {
            let item = report.items.iter().find(|i| i.key == key);
            if response.action && item.is_some_and(|i| i.waiver.is_some()) {
                op = Some(Operation::Fabrication(FabricationCommand::Unwaive {
                    key: key.clone(),
                }));
            } else if response.action {
                w.ticked.insert(key.clone());
                w.last = Some(key.clone());
                w.open_at(At::Row(key));
            } else if response.ticked {
                tick_row(w, &groups, &key, response.shift);
            }
        }
        Some(Asked::More(g)) => {
            if let Some((code, _)) = groups.get(g) {
                w.all.insert((*code).to_owned());
            }
        }
        None => {}
    }
    match form {
        (true, _) => {
            let keys: Vec<String> = w.ticked.iter().cloned().collect();
            let reason = w.reason.trim().to_owned();
            if !keys.is_empty() && (!required || !reason.is_empty()) {
                op = Some(Operation::Fabrication(FabricationCommand::Waive {
                    keys,
                    reason,
                    // The numbers accepted are the ones shown.
                    profile: under.map(|p| ProfileChoice::Profile(Box::new(p))),
                }));
                w.close();
            }
        }
        (false, true) => w.close(),
        (false, false) => {}
    }
    op
}

/// A row's title; of a finding whose waiver no longer holds, with why.
fn row_title(item: &PreflightItem) -> String {
    match &item.lapsed {
        Some(lapsed) => format!("{} \u{b7} {}", item.title, lapsed.text),
        None => item.title.clone(),
    }
}

/// A row's hover after its title: what it needs of the fab profile, what
/// fixes it, and its waiver.
fn row_tip(item: &PreflightItem) -> String {
    let mut tip = Vec::new();
    if let Some(need) = &item.needs {
        tip.push(need.text.clone());
        let more = need_tip(need);
        if !more.is_empty() {
            tip.push(more);
        }
    }
    if let Some(unstated) = &item.not_stated {
        tip.push(unstated.text.clone());
        tip.push(unstated.source.clone());
    }
    if let Some(waiver) = &item.waiver {
        tip.push(if waiver.reason.is_empty() {
            "Waived".to_owned()
        } else {
            format!("Waived: {}", waiver.reason)
        });
        tip.extend(waiver_words(waiver).map(|a| format!("Accepted: {a}")));
    }
    if let Some(lapsed) = &item.lapsed {
        tip.push(lapsed.text.clone());
    }
    if let Some(fix) = &item.fix {
        tip.push(fix.clone());
    }
    if item.blocks() && item.needs.is_none() && !item.offers_waiver() {
        tip.push("Cannot be waived".to_owned());
    }
    tip.join("\n")
}

/// Tick or untick the row `key`; with Shift, tick the run of its group
/// from the last row ticked to it. The form follows the row.
fn tick_row(w: &mut Waiving, groups: &[(&str, Vec<&PreflightItem>)], key: &str, shift: bool) {
    let run = shift
        .then(|| {
            let last = w.last.as_deref()?;
            let (_, items) = groups
                .iter()
                .find(|(_, items)| items.iter().any(|i| i.key == key))?;
            let a = items.iter().position(|i| i.key == last)?;
            let b = items.iter().position(|i| i.key == key)?;
            let (from, to) = (a.min(b), a.max(b));
            Some(
                items
                    .get(from..=to)?
                    .iter()
                    .filter(|i| waivable(i))
                    .map(|i| i.key.clone())
                    .collect::<Vec<_>>(),
            )
        })
        .flatten();
    match run {
        Some(keys) => w.ticked.extend(keys),
        None if w.ticked.remove(key) => {}
        None => {
            w.ticked.insert(key.to_owned());
        }
    }
    w.last = Some(key.to_owned());
    if w.ticked.is_empty() {
        w.close();
    } else if w.ticked.contains(key) {
        w.open_at(At::Row(key.to_owned()));
    }
}

/// The reason form under the row or group it was opened from: the reason,
/// then Cancel and "Waive n". Returns (waive, cancel).
fn reason_form(
    ui: &mut Ui,
    reason: &mut String,
    count: usize,
    reveal: bool,
    required: bool,
) -> (bool, bool) {
    let t = Tokens::get();
    let top = ui.cursor().top();
    ui.add_space(t.space_4);
    let field = kit::row(ui, "Reason", |ui| {
        kit::text_field(
            ui,
            "waive-reason",
            reason,
            if required { "Required" } else { "Optional" },
            false,
        )
    });
    let ready = !required || !reason.trim().is_empty();
    let mut out = (false, false);
    let label = if count == 1 {
        "Waive 1 finding".to_owned()
    } else {
        format!("Waive {count} findings")
    };
    kit::actions(ui, |ui| {
        if kit::primary(ui, &label, ready)
            .on_disabled_hover_text("Say why this is acceptable for this build")
            .clicked()
        {
            out.0 = true;
        }
        if sparksmith_ui::ui_kit::button(ui, "Cancel", sparksmith_ui::ui_kit::Button::Enabled(true))
            .clicked()
        {
            out.1 = true;
        }
    });
    ui.add_space(t.space_4);
    if reveal {
        field.request_focus();
        let rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), top..=ui.cursor().top());
        ui.scroll_to_rect(rect, None);
    }
    out
}

#[cfg(test)]
#[path = "production_tests.rs"]
mod tests;

#[cfg(test)]
mod track_b_tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn setup_mixed_dialog_engine()
    -> Result<(Engine, tempfile::TempDir, PathBuf), Box<dyn std::error::Error>> {
        let mut main_proj = Engine::showcase()?.project().clone();
        main_proj.name = "Main".into();
        let engine = Engine::from_file(sparksmith_core::format::EditorFile {
            version: sparksmith_core::format::FILE_VERSION,
            project: main_proj,
            drafts: Default::default(),
        })?;
        let tmp = tempfile::tempdir()?;
        let extra_path = tmp.path().join("daughter.sparksmith");
        let mut daughter = Engine::showcase()?.project().clone();
        daughter.name = "Daughter".into();
        sparksmith_io::persistence::write_project(
            &extra_path,
            &sparksmith_core::format::EditorFile {
                version: sparksmith_core::format::FILE_VERSION,
                project: daughter,
                drafts: Default::default(),
            },
        )?;
        Ok((engine, tmp, extra_path))
    }

    /// D9 regression (a): repeated UI redraws with an unchanged mixed-panel
    /// plan run `mixed_panel_input_fingerprint` at most once (and zero times
    /// when the plan came from `start_mixed_panel_suggest` with its cached key).
    #[test]
    fn mixed_panel_repeated_redraws_cache_staleness_key() -> TestResult {
        let (engine, tmp, extra_path) = setup_mixed_dialog_engine()?;
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);

        let mut editor = PcbEditor::default();
        editor.open_production_in(None);
        {
            let d = editor.production.as_mut().ok_or("dialog closed")?;
            d.location = Some(tmp.path().to_path_buf());
            d.panel.mode = PanelMode::Mixed;
            d.panel.mixed.add_board_from_path(extra_path)?;
            d.start_mixed_panel_suggest(&ctx, &engine);
            d.wait_mixed_suggest();
            assert!(
                d.panel.mixed.plan.is_some(),
                "background suggest must produce a plan: {:?}",
                d.panel.error
            );
            assert_eq!(d.panel.mixed.fingerprint_eval_count, 0);
        }

        // Run 10 consecutive UI frames with no edits -> 0 fingerprint evaluations!
        for _ in 0..10 {
            let _ = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(700.0, 1400.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let _ = editor.subject_slot(ui, &engine);
                },
            );
        }
        {
            let d = editor.production.as_mut().ok_or("dialog closed")?;
            assert_eq!(
                d.panel.mixed.fingerprint_eval_count, 0,
                "idle redraws after background suggest must run 0 fingerprint serializations"
            );

            // Mutating a form field changes the cheap staleness key -> runs
            // fingerprint at most ONCE across another 10 idle redraws!
            d.panel.mixed.extra_boards[0].count = "2".into();
        }
        for _ in 0..10 {
            let _ = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(700.0, 1400.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let _ = editor.subject_slot(ui, &engine);
                },
            );
        }
        let d = editor.production.as_mut().ok_or("dialog closed")?;
        assert_eq!(
            d.panel.mixed.fingerprint_eval_count, 1,
            "repeated redraws after a single edit must run fingerprint at most once"
        );
        Ok(())
    }

    /// D9 regression (b): cancelling a mixed-panel export during readback
    /// returns cancelled/stopped and leaves ZERO published files at destination.
    #[test]
    fn mixed_panel_export_cancel_during_readback_writes_nothing() -> TestResult {
        let (engine, tmp, extra_path) = setup_mixed_dialog_engine()?;
        let ctx = egui::Context::default();
        let mut d = ProductionDialog::new(None, Some(tmp.path().to_path_buf()));
        d.panel.mode = PanelMode::Mixed;
        d.panel.mixed.add_board_from_path(extra_path)?;
        d.options.outputs.odb = true;
        d.start_mixed_panel_suggest(&ctx, &engine);
        d.wait_mixed_suggest();
        let plan = d.panel.mixed.plan.clone().ok_or("missing mixed plan")?;

        // 1. Direct staged cancellation during step 4 (readback) via ControlFlow::Break(()).
        let out_direct = tmp.path().join("cancelled-during-readback");
        let (boards, _) =
            build_mixed_panel_request_and_boards(&d, engine.project(), &engine.document().drafts)?;
        let effective =
            ReleaseCapabilities::for_kind(ReleaseKind::MixedPanel).mask(d.options.outputs);
        let req = MixedPanelExportRequest {
            output: out_direct.clone(),
            zip: false,
            stem: "duo".into(),
            profile: None,
            options: FabricationOptions {
                base_name: Some("duo".into()),
                outputs: effective,
                ..d.options.clone()
            },
            boards: &boards,
            plan: &plan,
        };
        let mut saw_readback = false;
        let res = export_mixed_panel_staged(&req, engine.check_settings(), &mut |p| {
            if p.step == 4 {
                saw_readback = true;
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(
            saw_readback,
            "expected progress callback to reach step 4 readback, got: {res:?}"
        );
        let err = res.err().ok_or("expected cancelled export to return Err")?;
        assert_eq!(
            err.diagnostic().rule.as_deref(),
            Some(fabrication::readback::STOPPED),
            "expected fabrication.stopped error, got: {err}"
        );
        assert!(
            !out_direct.exists(),
            "cancelled mixed-panel export must leave zero published files"
        );

        // 2. Background worker cancellation via `start_export_mixed_panel` + `stop()`
        //    when readback step 4 starts.
        let out_bg = tmp.path().join("cancelled-bg-readback");
        d.start_export_mixed_panel(&ctx, &engine, out_bg.clone(), "duo".into());
        assert!(d.busy(), "mixed-panel export must run on background worker");
        let mut stopped = false;
        while d.busy() {
            d.poll_export(&ctx);
            if let Some(p) = &d.progress
                && p.step >= 4
                && !stopped
            {
                d.stop();
                stopped = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        if stopped {
            assert!(
                d.written.is_none(),
                "stopped background mixed-panel export must not report written files"
            );
            assert!(
                d.refusal.as_deref().is_some_and(|r| r.contains("stopped")),
                "expected stopped refusal, got: {:?}",
                d.refusal
            );
            assert!(
                !out_bg.exists(),
                "stopped background mixed-panel export must publish zero files"
            );
        }
        Ok(())
    }

    /// D5 Desktop UI regression: `Files` section reflects core `ReleaseCapabilities`
    /// notes and disables unsupported formats across RegularPanel and MixedPanel.
    #[test]
    fn files_section_shows_core_release_capability_notes() -> TestResult {
        let (engine, tmp, _) = setup_mixed_dialog_engine()?;
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);

        let mut editor = PcbEditor::default();
        editor.open_production_in(None);
        {
            let d = editor.production.as_mut().ok_or("dialog closed")?;
            d.location = Some(tmp.path().to_path_buf());
            d.panel.mode = PanelMode::Mixed;
        }
        let output = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(700.0, 1400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = editor.subject_slot(ui, &engine);
            },
        );
        fn find_pos(shape: &egui::Shape, label: &str, out: &mut Vec<egui::Pos2>) {
            match shape {
                egui::Shape::Vec(v) => v.iter().for_each(|s| find_pos(s, label, out)),
                egui::Shape::Text(t) if t.galley.job.text == label => {
                    out.push(t.pos + t.galley.size() * 0.5);
                }
                _ => {}
            }
        }
        // Expand the collapsed FILES section by clicking its header.
        let mut files_pos = Vec::new();
        for s in &output.shapes {
            find_pos(&s.shape, "FILES", &mut files_pos);
        }
        let header_pt = *files_pos.first().ok_or("missing FILES section header")?;
        let click_events = vec![
            egui::Event::PointerMoved(header_pt),
            egui::Event::PointerButton {
                pos: header_pt,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: header_pt,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let _ = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(700.0, 1400.0),
                )),
                events: click_events,
                ..Default::default()
            },
            |ui| {
                let _ = editor.subject_slot(ui, &engine);
            },
        );
        let output = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(700.0, 1400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = editor.subject_slot(ui, &engine);
            },
        );
        fn collect_text(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Vec(v) => v.iter().for_each(|s| collect_text(s, out)),
                egui::Shape::Text(t) => out.push(t.galley.job.text.clone()),
                _ => {}
            }
        }
        let mut shown = Vec::new();
        for s in &output.shapes {
            collect_text(&s.shape, &mut shown);
        }
        let expected_note = ReleaseCapabilities::unsupported_note(ReleaseKind::MixedPanel)
            .ok_or("expected MixedPanel capability note")?;
        assert!(
            shown.iter().any(|t| t == expected_note),
            "expected core capability note '{expected_note}' in UI: {shown:?}"
        );
        Ok(())
    }
}
