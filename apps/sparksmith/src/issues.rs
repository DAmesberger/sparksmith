//! The Issues surface's app side: it only presents what `project.issues`
//! returns, adding Fix launchers and locate (docs/sidebar-ia.md, "Issues").
//!
//! The app never computes, merges or rewords findings itself: severity,
//! groups, titles, details and object names come from
//! `sparksmith_core::issues`. This module holds the Issues card's state (open,
//! scope, filter, folds, the shown issue), lays out the card body, the
//! canvas count badge and the "Showing" pill, gives the ribbon toggle and
//! the Browser their counts, and routes locate to the workspace that shows
//! an issue's objects through [`Locate`].
//!
//! Every query is cached per document revision, so a frame that changes
//! nothing asks core nothing.
use crate::kit::{
    self,
    issues_list::{
        IssueGroupView, IssueListEvent, IssueRowView, IssueSource, Reason, RowAction, Waived,
        WaivedView,
    },
    list::RowKey,
    severity::Level,
};
use crate::refusal::{self, Origin};
use crate::shell::Workspace;
use egui::{Align, Layout, Rect, Ui, UiBuilder, pos2, vec2};
#[cfg(test)]
use sparksmith_core::QueryResult;
use sparksmith_core::fabrication::{FabricationCommand, preflight};
use sparksmith_core::ids::TerminalId;
use sparksmith_core::issues::{
    IssueArea, IssueCounts, IssueReport, IssueRow, IssueScope, Severity,
};
use sparksmith_core::library::Definition;
use sparksmith_core::{DefinitionId, Engine, Id, ObjectRef, Operation};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Selecting and framing the objects an issue refers to. Each editor
/// implements it for the object kinds its workspace shows, switching tabs
/// as needed; the app routes across workspaces ([`route`]). Locate changes
/// selection and camera only, never the document or its geometry.
pub trait Locate {
    /// Select and frame every object of `refs` this editor shows. Returns
    /// whether it showed at least one.
    fn locate(&mut self, engine: &Engine, refs: &[ObjectRef]) -> bool;
}

/// A dialog an issue's Fix opens. Each issues its own typed operation.
#[allow(dead_code, reason = "the dialogs exist; no FIXES entry opens them yet")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FixDialog {
    AssignPads,
    ChoosePart,
    ResolveParts,
    UpdatePcb,
    UpdateInstances,
    Mapping,
    /// The Design rules panel at the rule a board finding rests on.
    DesignRules(crate::pcb_editor::RuleTopic),
}

/// What an issue's Fix button does. Only issues that a typed command, or a
/// dialog that issues one, resolves get a Fix.
#[derive(Clone, Debug)]
pub enum Fix {
    /// Apply this operation through the one command engine; `done` is the
    /// toast that offers Undo once it applied.
    Apply {
        label: &'static str,
        done: &'static str,
        operation: Box<Operation>,
    },
    /// Open a dialog whose primary issues the operation.
    Open {
        label: &'static str,
        dialog: FixDialog,
    },
    /// Switch the board to a fab profile that allows what a row needs
    /// ("Switch to …", computed by `fabrication.profile_suggestions`):
    /// one `rules.set_fab_profile`, toasted with Undo.
    Switch {
        label: String,
        operation: Box<Operation>,
    },
}

impl Fix {
    pub fn label(&self) -> &str {
        match self {
            Self::Apply { label, .. } | Self::Open { label, .. } => label,
            Self::Switch { label, .. } => label,
        }
    }

    /// A dialog that acts on every issue of its group at once (Update PCB
    /// places every unplaced instance); its Fix sits on the group header.
    fn group_wide(&self) -> bool {
        matches!(
            self,
            Self::Open {
                dialog: FixDialog::UpdatePcb | FixDialog::ResolveParts,
                ..
            }
        )
    }
}

/// The rule codes that have a Fix, and the Fix. Only dialogs the app can
/// open today are listed; the W slices add Assign pads and Choose part when
/// their dialogs exist.
const FIXES: &[(&str, &str, FixDialog)] = &[
    ("board.unplaced", "Update PCB…", FixDialog::UpdatePcb),
    (
        "purchasing.no_part",
        "Resolve parts…",
        FixDialog::ResolveParts,
    ),
];

/// The Fix for `row`, if it has one.
pub fn fix(row: &IssueRow) -> Option<Fix> {
    no_connect_fix(row).or_else(|| dialog_fix(row))
}

/// An unconnected terminal's Fix marks it no-connect; a connected
/// no-connect terminal's clears the mark. One `instance.set_no_connect`
/// over the row's terminals, when they are of one instance.
fn no_connect_fix(row: &IssueRow) -> Option<Fix> {
    let (label, done, no_connect) = match row.group.code.as_str() {
        "instance.terminal_unaccounted" => ("Mark no-connect", "Marked no-connect", true),
        "instance.no_connect_connected" => ("Clear no-connect", "Cleared no-connect", false),
        _ => return None,
    };
    let mut instance = None;
    let mut terminals = BTreeSet::new();
    for object in row.objects() {
        if let ObjectRef::Terminal { endpoint } = object {
            if *instance.get_or_insert(endpoint.instance) != endpoint.instance {
                return None;
            }
            terminals.insert(endpoint.terminal);
        }
    }
    let operation = Operation::Instance(sparksmith_core::InstanceCommand::SetNoConnect {
        instance: instance?,
        terminals: terminals.into_iter().collect(),
        no_connect,
    });
    Some(Fix::Apply {
        label,
        done,
        operation: Box::new(operation),
    })
}

fn dialog_fix(row: &IssueRow) -> Option<Fix> {
    FIXES
        .iter()
        .find(|(code, _, _)| *code == row.group.code)
        .map(|(_, label, dialog)| Fix::Open {
            label,
            dialog: *dialog,
        })
        .or_else(|| {
            crate::pcb_editor::rule_topic_for(&row.group.code).map(|topic| Fix::Open {
                label: "Show rule",
                dialog: FixDialog::DesignRules(topic),
            })
        })
}

/// The issue area a workspace shows by default.
pub fn area(workspace: Workspace) -> IssueArea {
    match workspace {
        Workspace::Part => IssueArea::Component,
        Workspace::Schematic => IssueArea::Schematic,
        Workspace::Pcb => IssueArea::Board,
    }
}

/// The workspace that shows an area's issues.
pub fn workspace(area: IssueArea) -> Workspace {
    match area {
        IssueArea::Component => Workspace::Part,
        IssueArea::Schematic => Workspace::Schematic,
        IssueArea::Board => Workspace::Pcb,
    }
}

/// An area by its workspace's name.
fn area_label(area: IssueArea) -> &'static str {
    workspace(area).label()
}

/// One `project.issues` answer. A refusal is kept as such, so no surface
/// mistakes it for "no issues"; nor is a report still being made.
#[derive(Clone, Debug)]
pub enum Answer {
    Report(Arc<IssueReport>),
    /// The query refused; the text says why, in plain words.
    Refused(String),
    /// The first report is still being made (off the UI thread).
    Pending,
}

impl Answer {
    #[cfg(test)]
    pub(crate) fn of(result: sparksmith_core::Result<QueryResult>) -> Self {
        match result {
            Ok(QueryResult::Issues(report)) => Self::Report(Arc::new(report)),
            Ok(_) => Self::Refused("The checks gave an unexpected answer".into()),
            Err(error) => Self::Refused(crate::refusal::shown_error(&error)),
        }
    }

    pub fn report(&self) -> Option<&Arc<IssueReport>> {
        match self {
            Self::Report(report) => Some(report),
            Self::Refused(_) | Self::Pending => None,
        }
    }

    /// The answer for `scope`, from this answer for every area
    /// ([`IssueReport::scoped`]).
    pub fn scoped(&self, scope: &IssueScope, project: &sparksmith_core::Project) -> Self {
        match (self, scope) {
            (Self::Report(_), IssueScope::All) => self.clone(),
            (Self::Report(report), scope) => Self::Report(Arc::new(report.scoped(scope, project))),
            (Self::Refused(_) | Self::Pending, _) => self.clone(),
        }
    }
}

/// The identity of an answer for every area: its report's allocation.
fn identity(answer: &Answer) -> Option<usize> {
    answer.report().map(|r| Arc::as_ptr(r) as usize)
}

/// One view's answer, projected from the one report of every area
/// ([`crate::issue_reports`]) and kept until that report or the scope
/// changes: a selection change projects, it never runs a check.
#[derive(Default)]
struct Slot {
    cached: Option<(usize, IssueScope, Answer)>,
}

impl Slot {
    fn get(&mut self, engine: &Engine, all: &Option<Answer>, scope: IssueScope) -> Answer {
        let Some(all) = all else {
            return Answer::Pending;
        };
        let Some(at) = identity(all) else {
            return all.clone();
        };
        if let Some((cached, cached_scope, answer)) = &self.cached
            && *cached == at
            && *cached_scope == scope
        {
            return answer.clone();
        }
        let answer = all.scoped(&scope, engine.project());
        self.cached = Some((at, scope, answer.clone()));
        answer
    }
}

/// What the Issues bar shows: the active workspace's counts and the
/// blockers elsewhere, or that the issues could not be counted.
#[derive(Clone, Debug, PartialEq)]
pub enum Summary {
    Counted {
        checking: bool,
        counts: IssueCounts,
        /// Areas outside the workspace that hold blockers ("2 blocking in
        /// Component"), count first so a clipped bar still shows it.
        elsewhere: Option<String>,
    },
    /// The query refused: the bar says so rather than show no counts.
    NotCounted(String),
}

impl Summary {
    fn of(answer: &Answer) -> Self {
        match answer {
            Answer::Report(report) => Self::from_report(report),
            Answer::Refused(why) => Self::NotCounted(why.clone()),
            Answer::Pending => Self::NotCounted(CHECKING.into()),
        }
    }

    fn from_report(report: &IssueReport) -> Self {
        let elsewhere: Vec<String> = report
            .elsewhere
            .iter()
            .filter(|a| a.blocking > 0)
            .map(|a| format!("{} blocking in {}", a.blocking, area_label(a.area)))
            .collect();
        Self::Counted {
            checking: false,
            counts: report.counts,
            elsewhere: (!elsewhere.is_empty()).then(|| elsewhere.join(" · ")),
        }
    }

    pub fn checking_changes(&self) -> bool {
        matches!(self, Self::Counted { checking: true, .. })
    }

    /// The counts, or `None` while not counted.
    pub fn counts(&self) -> Option<IssueCounts> {
        match self {
            Self::Counted { counts, .. } => Some(*counts),
            Self::NotCounted(_) => None,
        }
    }
}

/// The Selection scope's empty list when the selection names nothing it
/// lists (nothing selected, or a sheet symbol or drawing, which it does not
/// cover): which scope lists the issues the bar counts here.
fn nothing_selected(summary: &Summary, workspace: Workspace) -> String {
    let here = match summary {
        Summary::Counted { counts, .. } => {
            counts.error + counts.warning + counts.to_do + counts.info
        }
        Summary::NotCounted(_) => 0,
    };
    let only = format!("{} only", workspace.label());
    match here {
        0 => "Select an object to list its issues".to_owned(),
        1 => format!("None on the selection; {only} lists the 1 issue here"),
        n => format!("None on the selection; {only} lists the {n} issues here"),
    }
}

/// What an empty list says.
struct EmptyText {
    /// The Selection scope with nothing selected.
    idle: String,
    /// Nothing found: "No issues", or why they could not be.
    none: &'static str,
}

/// In place of "No issues" on the bar and in the list: a board without a
/// fab profile has no limits to check, so finding nothing is not a pass.
const NO_PROFILE: &str = "No fab profile";
const CHOOSE_PROFILE: &str =
    "No fab profile, so no clearance is checked: choose one (Board › Rules)";

/// Shown on the bar while the issues cannot be counted, in place of counts.
const NOT_COUNTED: &str = "Not counted";

/// Why nothing is counted yet: the first report is being made.
pub const CHECKING_CHANGES: &str = "Checking changes…";
const CHECKING: &str = "The checks are still running";

/// Which issues the card lists. The bar always counts the workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    /// The active workspace's area, the default.
    #[default]
    Workspace,
    All,
    /// Issues on the selected objects.
    Selection,
}

/// The issue the canvas pill names, located last.
#[derive(Clone, Debug, PartialEq)]
struct Shown {
    key: String,
    title: String,
    level: Level,
}

/// The width of the "Showing" row besides its text: the ‹ and › buttons,
/// the pill's glyph, × and padding.
const PILL_CHROME: f32 = 132.0;

/// The canvas's top-right corner kept for the count badge ("× 38 ○ 15"),
/// so the pill never covers it.
const BADGE_RESERVE: f32 = 120.0;

/// What the app should do for the Issues surface this frame.
#[derive(Clone, Debug)]
pub enum Request {
    /// Select and frame these objects, preferring the area's workspace.
    /// A pin-configuration (`config.*`) issue also opens the pin-mux panel
    /// of its instance at its pin ([`PinMuxTarget`]).
    Locate {
        refs: Vec<ObjectRef>,
        area: IssueArea,
        pin_mux: Option<PinMuxTarget>,
    },
    Fix(Fix),
    Help {
        code: sparksmith_core::diagnostics::FindingCode,
        fix: Option<Fix>,
    },
}

/// The instance whose pin-mux panel a `config.*` issue opens, and the pin
/// it focuses: the first instance `refs` name, with its first named pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinMuxTarget {
    pub instance: Id,
    pub terminal: Option<TerminalId>,
}

/// The pin-mux panel a located issue opens: only `config.*` codes (pin
/// functions, requirements, rules and pin options) do.
pub fn pin_mux_target(code: &str, refs: &[ObjectRef]) -> Option<PinMuxTarget> {
    if !code.starts_with("config.") {
        return None;
    }
    let instance = refs.iter().find_map(|r| match *r {
        ObjectRef::Instance { id } => Some(id),
        ObjectRef::Terminal { endpoint } => Some(endpoint.instance),
        _ => None,
    })?;
    let terminal = refs.iter().find_map(|r| match *r {
        ObjectRef::Terminal { endpoint } if endpoint.instance == instance => {
            Some(endpoint.terminal)
        }
        _ => None,
    });
    Some(PinMuxTarget { instance, terminal })
}

/// The fold key of a row: core's group code and key.
fn group_key(row: &IssueRow) -> String {
    format!("{}\u{1f}{}", row.group.code, row.group.key)
}

/// A row's identity across frames and revisions, for its disclosure and the
/// pill: its group, title and the objects of its primary finding.
fn row_key(row: &IssueRow) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{:?}",
        group_key(row),
        row.title,
        row.finding.objects
    )
}

/// One group of the list as laid out: rows in core's order.
#[derive(Clone, Debug)]
struct Group {
    key: String,
    level: Level,
    title: String,
    /// Indices into the report's rows.
    rows: Vec<usize>,
    /// A group-wide Fix; its rows then carry none.
    fix: Option<Fix>,
}

/// Groups error and warning groups start open; to do and info start folded.
fn opens_by_default(level: Level) -> bool {
    matches!(level, Level::Error | Level::Warning)
}

/// The report's rows grouped by core's fold key, in core's order (most
/// severe first), keeping only `filter`'s severity when given. Nothing is
/// capped and no row is dropped other than by the filter.
fn groups(report: &IssueReport, filter: Option<Severity>) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    let mut at: BTreeMap<String, usize> = BTreeMap::new();
    for (index, row) in report.rows.iter().enumerate() {
        if filter.is_some_and(|s| s != row.severity) {
            continue;
        }
        let key = group_key(row);
        let level = Level::from(row.severity);
        match at.get(&key) {
            Some(&g) => {
                let group = &mut out[g];
                group.rows.push(index);
                group.level = group.level.min(level);
            }
            None => {
                at.insert(key.clone(), out.len());
                out.push(Group {
                    key,
                    level,
                    title: row.group.title.clone(),
                    rows: vec![index],
                    fix: None,
                });
            }
        }
    }
    for group in &mut out {
        let fixes: Vec<Option<Fix>> = group.rows.iter().map(|&i| fix(&report.rows[i])).collect();
        if let Some(Some(first)) = fixes.first()
            && first.group_wide()
            && fixes
                .iter()
                .all(|f| f.as_ref().map(Fix::label) == Some(first.label()))
        {
            group.fix = Some(first.clone());
        }
    }
    out
}

/// The rows of `groups` in list order, as the pill's ‹ › walk them.
fn flat(groups: &[Group]) -> Vec<usize> {
    groups.iter().flat_map(|g| g.rows.iter().copied()).collect()
}

/// The object names and list keys of every row of a report, from core,
/// computed once per report.
struct Names {
    report: Arc<IssueReport>,
    rows: Vec<Vec<String>>,
    keys: Vec<RowKey>,
}

fn names_of(engine: &Engine, report: &Arc<IssueReport>) -> Names {
    let objects: Vec<ObjectRef> = report
        .rows
        .iter()
        .flat_map(|r| r.objects().copied())
        .collect();
    let mut all =
        sparksmith_core::issues::object_names(engine.project(), engine.drafts(), &objects)
            .into_iter();
    let rows = report
        .rows
        .iter()
        .map(|r| all.by_ref().take(r.objects().count()).collect())
        .collect();
    Names {
        report: report.clone(),
        rows,
        keys: report.rows.iter().map(|r| RowKey::of(row_key(r))).collect(),
    }
}

/// The findings a row merges: its own and the ones merged into it.
fn findings(row: &IssueRow) -> impl Iterator<Item = &sparksmith_core::Finding> {
    std::iter::once(&row.finding).chain(&row.also)
}

/// Whether a row offers Waive…: no finding of it blocks a stage (a waiver
/// is for production only) or is one core never lets be waived, and the
/// row needs nothing more of the fab profile (a profile that allows it, or
/// a design change, resolves that; never a waiver).
fn waivable(row: &IssueRow) -> bool {
    row.blocks().is_none()
        && row.needs.is_empty()
        && findings(row).all(|f| preflight::can_waive(&f.code))
}

/// Whether a row is of what the fab profile does not state: a finding with
/// a requirement that asks no other profile, or one of a kind that always
/// does. Its waiver needs a reason.
fn unstated(row: &IssueRow) -> bool {
    findings(row).any(|f| {
        preflight::needs_reason(&f.code) || f.requirement.is_some() && row.needs.is_empty()
    })
}

/// The "Switch to …" of a row that needs more of the fab profile: to the
/// first installed profile that allows the whole board.
fn switch(
    row: &IssueRow,
    engine: &Engine,
    suggested: Option<&crate::fab_suggestions::Suggested>,
) -> Option<Fix> {
    if row.needs.is_empty() {
        return None;
    }
    let suggested = suggested?;
    let first = suggested.first()?;
    let operation = suggested.switch(engine, &first.id).ok()?;
    Some(Fix::Switch {
        label: crate::fab_suggestions::switch_label(first),
        operation: Box::new(operation),
    })
}

/// The label of a Fix [`fix`] gives (never a switch).
fn static_label(fix: &Fix) -> &'static str {
    match fix {
        Fix::Apply { label, .. } | Fix::Open { label, .. } => label,
        Fix::Switch { .. } => "",
    }
}

/// The waiver keys of every finding of a row, so waiving it removes the
/// whole row from the open list.
fn waiver_keys(row: &IssueRow) -> Vec<String> {
    let mut keys: Vec<String> = findings(row)
        .map(|f| preflight::key(&f.code, &f.objects))
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// The fold key of the Waived group in [`Surface::toggled`].
const WAIVED_FOLD: &str = "\u{1f}waived";

/// The project's waivers as the Waived group shows them: the objects each
/// names (the key holds its code and objects) and its reason, computed
/// once per document revision. Titles would need the production check,
/// so the objects stand in for them, with the value each accepted. A saved
/// waiver of a finding that may not be waived counts for nothing and is not
/// shown; one that no longer holds says so (its finding is listed above).
struct WaivedRows {
    at: sparksmith_core::ReportKey,
    /// Whether the report of that state was there to tell which hold.
    told: bool,
    /// The waiver keys, for Restore.
    keys: Vec<String>,
    views: Vec<WaivedView>,
}

/// `report` is the current state's, when it is made.
fn waived_rows(engine: &Engine, report: Option<&IssueReport>) -> WaivedRows {
    let project = engine.project();
    let waivers: Vec<_> = project
        .production
        .waivers
        .iter()
        .filter(|w| preflight::can_waive(w.key.split_whitespace().next().unwrap_or_default()))
        .collect();
    let parsed: Vec<Vec<ObjectRef>> = waivers
        .iter()
        .map(|w| {
            w.key
                .split_once(' ')
                .and_then(|(_, objects)| serde_json::from_str(objects).ok())
                .unwrap_or_default()
        })
        .collect();
    let all: Vec<ObjectRef> = parsed.iter().flatten().copied().collect();
    let open: BTreeSet<String> = report
        .into_iter()
        .flat_map(|r| &r.rows)
        .flat_map(findings)
        .map(|f| preflight::key(&f.code, &f.objects))
        .collect();
    let mut names =
        sparksmith_core::issues::object_names(project, engine.drafts(), &all).into_iter();
    let views = waivers
        .iter()
        .zip(&parsed)
        .map(|(w, objects)| {
            let named: Vec<String> = names.by_ref().take(objects.len()).collect();
            WaivedView {
                key: RowKey::of(("waived", &w.key)),
                name: if named.is_empty() {
                    "A finding without objects".to_owned()
                } else {
                    named.join(" \u{b7} ")
                },
                reason: waived_reason(w, open.contains(&w.key)),
            }
        })
        .collect();
    WaivedRows {
        at: engine.report_key(),
        told: report.is_some(),
        keys: waivers.iter().map(|w| w.key.clone()).collect(),
        views,
    }
}

/// What the Waived group says of a waiver: that its finding is open again,
/// what it accepted and its reason.
fn waived_reason(w: &sparksmith_core::model::production::Waiver, open: bool) -> String {
    let accepted = sparksmith_core::model::production::waiver_words(w);
    [
        open.then(|| "No longer holds".to_owned()),
        accepted.map(|a| format!("Accepted: {a}")),
        (!w.reason.is_empty()).then(|| w.reason.clone()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" \u{b7} ")
}

/// A waive reason being typed under a row.
#[derive(Clone, Debug, PartialEq)]
struct Waiving {
    /// The row, by its list key.
    key: RowKey,
    text: String,
    /// The engine's refusal of the last Enter.
    error: Option<String>,
    /// Give the field the keyboard on the next frame.
    start: bool,
    /// Enter sent the waiver; its refusal, if any, comes back next frame.
    sent: bool,
}

/// The Issues surface's state: the card's expansion, scope, filter, folds
/// and disclosures, the issue shown on the canvas, and the cached answers.
#[derive(Default)]
pub struct Surface {
    expanded: bool,
    scope: Scope,
    filter: Option<Severity>,
    /// Groups whose fold differs from their default.
    toggled: BTreeSet<String>,
    /// Rows whose details are disclosed, by their list key.
    open: BTreeSet<RowKey>,
    shown: Option<Shown>,
    /// The one report of every area, shared with the PCB inspector.
    reports: crate::issue_reports::SharedReports,
    area: Slot,
    selection: Slot,
    names: Option<Names>,
    badges: Option<(crate::issue_reports::ViewKey, Arc<Badges>)>,
    waived: Option<Arc<WaivedRows>>,
    waiving: Option<Waiving>,
    action_key: Option<sparksmith_core::ReportKey>,
    /// A row's right-click menu, by the row's key.
    menu: crate::context_menu::State<String>,
    /// The installed fab profiles that allow what rows need, per state.
    pub(crate) suggestions: crate::fab_suggestions::Cache,
    /// Library updates & faulty-part advisories from ready sources.
    library_updates: Arc<Vec<sparksmith_core::catalog::UpdateAvailable>>,
    /// One-click "Update project copy" triggered from an advisory banner.
    library_update: Option<crate::library_sources::FolderPick>,
}

/// Shared faulty-part advisory banner for Issues panel and Schematic/PCB Part
/// Inspectors: red Error badge (`Yanked`) for `library.yanked` or amber Warning
/// badge (`Advisory`) for `library.advisory`, with advisory message, `Fixed in`
/// hint, and one-click `"Update project copy"` button when a newer revision exists.
pub fn render_advisory_banner(
    ui: &mut Ui,
    update: &sparksmith_core::catalog::UpdateAvailable,
    part_name: &str,
) -> Option<crate::library_sources::FolderPick> {
    let advisory = update.advisory.as_ref()?;
    let yanked_or_error = advisory.is_yanked_or_error();
    let (badge_text, badge_fill) = if yanked_or_error {
        (
            if advisory.yanked { "Yanked" } else { "Error" },
            egui::Color32::from_rgb(185, 28, 28),
        )
    } else {
        ("Advisory", egui::Color32::from_rgb(180, 83, 9))
    };
    let mut picked = None;
    let t = Tokens::get();
    egui::Frame::NONE
        .fill(if yanked_or_error {
            egui::Color32::from_rgba_unmultiplied(185, 28, 28, 24)
        } else {
            egui::Color32::from_rgba_unmultiplied(180, 83, 9, 24)
        })
        .stroke(egui::Stroke::new(1.0, badge_fill))
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let level = if yanked_or_error {
                    Level::Error
                } else {
                    Level::Warning
                };
                kit::state_chip(ui, Some(level), badge_text);
                if !part_name.is_empty() {
                    kit::status(ui, part_name, kit::Tone::Note);
                }
            });
            let fixed = advisory
                .fixed_in
                .map(|v| format!(" Fixed in {v}."))
                .unwrap_or_default();
            ui.label(
                egui::RichText::new(format!("{}{fixed}", advisory.message.trim()))
                    .size(t.font_small),
            );
            if update.latest > update.origin.revision
                && ui_kit::button(ui, "Update project copy", ui_kit::Button::Normal).clicked()
            {
                picked = Some(crate::library_sources::FolderPick {
                    library: update.origin.library,
                    lineage: update.origin.lineage,
                    revision: update.latest,
                    name: part_name.to_owned(),
                });
            }
        });
    picked
}

/// An issue row menu's actions: the row's own Locate and Fix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAct {
    Locate,
    Fix,
}

/// The rows of an issue row's menu: Locate, and the row's Fix when the
/// row offers one (a Fix for its whole group sits on the group header).
pub fn row_menu(row: &IssueRow) -> crate::context_menu::Rows<RowAct> {
    use crate::context_menu::Entry;
    let mut rows = vec![Some(Entry::act("Locate", "zoom", RowAct::Locate, true))];
    if let Some(fix) = fix(row).filter(|f| !f.group_wide()) {
        rows.push(Some(Entry::act(fix.label(), "update", RowAct::Fix, true)));
    }
    rows
}

impl Surface {
    /// A surface whose views project from `reports`, the window's one
    /// report of every area.
    pub fn with_reports(reports: crate::issue_reports::SharedReports) -> Self {
        Self {
            reports,
            ..Self::default()
        }
    }

    /// Another document was opened: only how the person shows the card is
    /// kept; a waive being typed and the rows opened were the old one's.
    pub fn document_opened(&mut self) {
        let old = std::mem::take(self);
        *self = Self {
            expanded: old.expanded,
            scope: old.scope,
            filter: old.filter,
            reports: old.reports,
            // Kept per check state, which names the document.
            suggestions: old.suggestions,
            ..Self::default()
        };
    }

    /// The newest report of every area ([`crate::issue_reports`]).
    fn whole(&self, engine: &Engine) -> Option<Answer> {
        self.reports.latest(engine)
    }

    pub fn has_current_report(&self, engine: &Engine) -> bool {
        self.reports.shows(engine.report_key())
    }

    pub fn selection_help(
        &self,
        engine: &Engine,
        selection: &[ObjectRef],
    ) -> Option<(sparksmith_core::diagnostics::FindingCode, Option<Fix>)> {
        if selection.is_empty() {
            return None;
        }
        let answer = self.whole(engine)?;
        let row = answer
            .report()?
            .rows
            .iter()
            .find(|row| row.objects().any(|object| selection.contains(object)))?;
        Some((
            row.finding.code,
            self.has_current_report(engine).then(|| fix(row)).flatten(),
        ))
    }

    pub fn expanded(&self) -> bool {
        self.expanded
    }

    /// Update the ready library sources' updates & faulty-part advisories.
    pub fn set_updates(&mut self, updates: Arc<Vec<sparksmith_core::catalog::UpdateAvailable>>) {
        self.library_updates = updates;
    }

    /// Claim a one-click `"Update project copy"` requested from an advisory banner.
    pub fn take_library_update(&mut self) -> Option<crate::library_sources::FolderPick> {
        self.library_update.take()
    }

    /// Expand or collapse the card (the bar, the ribbon toggle, the badge).
    pub fn toggle(&mut self) {
        self.expanded = !self.expanded;
    }

    /// Expand the card (a toast's Show).
    pub fn open(&mut self) {
        self.expanded = true;
    }

    /// Collapse the card to its bottom bar (e.g. when a docked dialog opens).
    pub fn collapse(&mut self) {
        self.expanded = false;
    }

    /// Expand the card on what a card's issue slot counted: the selected
    /// object, or for the Board or sheet card (`whole`) the workspace.
    pub fn show_slot(&mut self, whole: bool) {
        self.expanded = true;
        self.scope = if whole {
            Scope::Workspace
        } else {
            Scope::Selection
        };
    }

    /// The bar's counts: always the active workspace, whatever the card
    /// lists, so a blocker is never out of the count.
    pub fn summary(&mut self, engine: &Engine, workspace: Workspace) -> Summary {
        let whole = self.whole(engine);
        let mut summary = Summary::of(&self.area.get(
            engine,
            &whole,
            IssueScope::Area {
                area: area(workspace),
            },
        ));
        if let Summary::Counted { checking, .. } = &mut summary {
            *checking = !self.has_current_report(engine);
        }
        summary
    }

    /// The bar's counts of `engine`'s current state, checked here when its
    /// report has not arrived: what a step that reports its new issues
    /// (a placement's toast) compares, before and after.
    pub fn counted_now(&mut self, engine: &Engine, workspace: Workspace) -> Summary {
        let whole = Some(self.reports.current(engine));
        Summary::of(&self.area.get(
            engine,
            &whole,
            IssueScope::Area {
                area: area(workspace),
            },
        ))
    }

    /// Wait for the report of `engine`'s current state (tests that check
    /// what a view shows right after an edit): [`SharedReports::wait`].
    #[cfg(test)]
    pub(crate) fn wait_current(&self, engine: &Engine) -> Result<(), String> {
        self.reports.wait(engine)
    }

    /// Whether the report of `engine`'s current state has arrived; never
    /// waits (tests that draw frames meanwhile).
    #[cfg(test)]
    pub(crate) fn current_arrived(&self, engine: &Engine) -> bool {
        self.reports.arrived(engine)
    }

    /// The answer the card lists for its scope.
    fn listed(&mut self, engine: &Engine, workspace: Workspace, selection: &[ObjectRef]) -> Answer {
        let whole = self.whole(engine);
        match self.scope {
            Scope::Workspace => self.area.get(
                engine,
                &whole,
                IssueScope::Area {
                    area: area(workspace),
                },
            ),
            Scope::All => whole.unwrap_or(Answer::Pending),
            Scope::Selection => self.selection.get(
                engine,
                &whole,
                IssueScope::Selection {
                    objects: selection.to_vec(),
                },
            ),
        }
    }

    fn names(&mut self, engine: &Engine, report: &Arc<IssueReport>) -> &[Vec<String>] {
        if !self
            .names
            .as_ref()
            .is_some_and(|n| Arc::ptr_eq(&n.report, report))
        {
            self.names = Some(names_of(engine, report));
        }
        self.names.as_ref().map_or(&[], |n| n.rows.as_slice())
    }

    fn is_open(&self, group: &Group) -> bool {
        opens_by_default(group.level) != self.toggled.contains(&group.key)
    }

    /// The Issues card: the always-visible bar and, expanded, the scope and
    /// filter, the grouped list (the card's one scroll) and a pinned footer
    /// with the coverage hint and Copy report.
    pub fn card(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
        workspace: Workspace,
        selection: &[ObjectRef],
    ) -> Option<Request> {
        let t = Tokens::get();
        let top = ui.max_rect().top();
        let summary = self.summary(engine, workspace);
        let zero = IssueCounts::default();
        let (base_counts, elsewhere, tip) = match &summary {
            Summary::Counted {
                counts, elsewhere, ..
            } => (counts, elsewhere.as_deref(), None),
            Summary::NotCounted(why) => (&zero, Some(NOT_COUNTED), Some(why.as_str())),
        };
        let mut counts_with_advisories = *base_counts;
        for u in self.library_updates.iter() {
            if let Some(adv) = &u.advisory {
                if adv.is_yanked_or_error() {
                    counts_with_advisories.error += 1;
                } else {
                    counts_with_advisories.warning += 1;
                }
            }
        }
        let counts = &counts_with_advisories;
        let checking = summary.checking_changes().then(|| {
            elsewhere.map_or_else(
                || CHECKING_CHANGES.to_owned(),
                |note| format!("{CHECKING_CHANGES} · {note}"),
            )
        });
        let elsewhere = checking.as_deref().or(elsewhere);
        let unprofiled = engine.project().rules.profile.is_none();
        let unchecked =
            (unprofiled && workspace == Workspace::Pcb && tip.is_none()).then_some(NO_PROFILE);
        let mut bar = kit::issues_bar(ui, counts, self.expanded, elsewhere, unchecked);
        if let Some(tip) = tip {
            bar = bar.on_hover_text(tip);
        }
        if bar.clicked() {
            self.toggle();
        }
        if !self.expanded {
            return None;
        }
        kit::rule(ui);
        let pad = egui::Margin::symmetric(t.space_8 as i8, t.space_4 as i8);
        egui::Frame::NONE.inner_margin(pad).show(ui, |ui| {
            self.toolbar(ui, workspace);
            let advisories: Vec<_> = self
                .library_updates
                .iter()
                .filter(|u| u.advisory.is_some())
                .cloned()
                .collect();
            if !advisories.is_empty() {
                ui.add_space(t.space_4);
                for u in &advisories {
                    let name = engine
                        .project()
                        .library
                        .describe_lineage(u.local.kind, u.local.id);
                    if let Some(pick) = render_advisory_banner(ui, u, &name) {
                        self.library_update = Some(pick);
                    }
                    ui.add_space(t.space_4);
                }
            }
        });
        let answer = self.listed(engine, workspace, selection);
        let empty = EmptyText {
            idle: nothing_selected(&summary, workspace),
            none: match self.scope {
                Scope::All if unprofiled => CHOOSE_PROFILE,
                Scope::Workspace if unprofiled && workspace == Workspace::Pcb => CHOOSE_PROFILE,
                _ => "No issues",
            },
        };
        // Below the toolbar: the list, then the footer as tall as its
        // wrapped coverage note was last frame. Too short a card gives the
        // list no room first; nothing is painted above the room it has.
        let full = ui.available_rect_before_wrap();
        let full = Rect::from_min_max(full.min, pos2(full.right(), full.bottom().max(full.top())));
        let footer_id = ui.scope_id().with("issues-footer-height");
        let least = t.control_height + 2.0 * t.space_4;
        let footer_height = ui
            .data(|d| d.get_temp::<f32>(footer_id))
            .unwrap_or(least)
            .max(least);
        let split = (full.bottom() - footer_height).max(full.top());
        let body = Rect::from_min_max(full.min, pos2(full.right(), split));
        let footer =
            Rect::from_min_size(pos2(full.left(), split), vec2(full.width(), footer_height));
        let mut request = None;
        let report = answer.report().cloned();
        // The list is the card's one scroll (virtualised, with sticky
        // group headers); a hint takes only its own lines.
        let listed = ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(body));
            match &answer {
                Answer::Refused(why) => hint(ui, "The issues could not be counted", why),
                Answer::Pending => hint(ui, "Checking the design", CHECKING),
                Answer::Report(report) => {
                    let (asked, height) =
                        self.list(ui, engine, report, selection, &empty, body.height());
                    request = asked;
                    height
                }
            }
        });
        kit::card::remember_issues_wants(ui.ctx(), body.top() - top + listed.inner + footer_height);
        let measured = ui
            .scope_builder(
                UiBuilder::new()
                    .max_rect(footer.shrink2(vec2(t.space_8, t.space_4)))
                    .layout(Layout::right_to_left(Align::Center)),
                |ui| {
                    ui.set_clip_rect(ui.clip_rect().intersect(full));
                    t.secondary_hline(ui.painter(), footer.x_range(), footer.top(), t.dialog_rule);
                    let Some(report) = &report else {
                        return least;
                    };
                    let copy = ui_kit::button(ui, "Copy report", ui_kit::Button::Small)
                        .on_hover_text("Copy every finding with its full text");
                    if copy.clicked() {
                        ui.ctx().copy_text(report_text(report));
                    }
                    // One line beside Copy report, its full text on hover,
                    // so a narrow column keeps its room for the list (E2E
                    // run 9 at 1024 × 560).
                    let room = ui.available_rect_before_wrap();
                    let note = Rect::from_min_max(
                        pos2(room.left(), copy.rect.top()),
                        pos2(
                            (room.right() - t.space_8).max(room.left()),
                            copy.rect.bottom(),
                        ),
                    );
                    kit::text::line(
                        ui,
                        ui.scope_id().with("coverage"),
                        note,
                        &report.coverage,
                        "What these checks cover",
                        egui::FontId::proportional(t.font_small),
                        t.form_dim,
                    );
                    copy.rect.height() + 2.0 * t.space_4
                },
            )
            .inner;
        if (measured - footer_height).abs() > 0.5 {
            ui.data_mut(|d| d.insert_temp(footer_id, measured));
            ui.ctx().request_repaint();
        }
        request
    }

    /// The scope and the severity filter: two dropdowns that share the
    /// column's width, so the card never grows wider than the column.
    fn toolbar(&mut self, ui: &mut Ui, workspace: Workspace) {
        let t = Tokens::get();
        let scopes = scope_labels(workspace);
        let filters = [
            (None, "Every kind".to_owned()),
            (Some(Severity::Error), "Errors".to_owned()),
            (Some(Severity::Warning), "Warnings".to_owned()),
            (Some(Severity::ToDo), "To do".to_owned()),
            (Some(Severity::Info), "Info".to_owned()),
        ];
        let half = ((ui.available_width() - t.space_4) / 2.0).max(0.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_4;
            ui.allocate_ui(vec2(half, t.control_height), |ui| {
                ui.set_max_width(half);
                kit::dropdown(ui, "issues-scope", &mut self.scope, &scopes);
            });
            ui.allocate_ui(vec2(half, t.control_height), |ui| {
                ui.set_max_width(half);
                kit::dropdown(ui, "issues-filter", &mut self.filter, &filters);
            });
        });
    }

    /// The project's waivers as the Waived group shows them, recomputed
    /// only when the document changes and once its report is made.
    fn waived(&mut self, engine: &Engine) -> Arc<WaivedRows> {
        let at = engine.report_key();
        let told = self.reports.shows(at);
        match &self.waived {
            Some(rows) if rows.at == at && rows.told == told => rows.clone(),
            _ => {
                let report = match self.reports.latest(engine).filter(|_| told) {
                    Some(Answer::Report(report)) => Some(report),
                    _ => None,
                };
                let rows = Arc::new(WaivedRows {
                    told,
                    ..waived_rows(engine, report.as_deref())
                });
                self.waived = Some(rows.clone());
                rows
            }
        }
    }

    /// The grouped list in a scroll `height` high, or why it is empty;
    /// returns what it asks for and the height it wants.
    fn list(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
        report: &Arc<IssueReport>,
        selection: &[ObjectRef],
        empty: &EmptyText,
        height: f32,
    ) -> (Option<Request>, f32) {
        let current = self.has_current_report(engine);
        let key = current.then(|| engine.report_key());
        if self.action_key != key {
            self.menu.close();
            self.waiving = None;
            self.action_key = key;
        }
        let groups = groups(report, self.filter);
        // Waivers are the project's: listed under every scope but the
        // selection's, and with every kind shown.
        let waived = self.waived(engine);
        let waived_rows: &[WaivedView] = if self.scope != Scope::Selection && self.filter.is_none()
        {
            &waived.views
        } else {
            &[]
        };
        if groups.is_empty() && waived_rows.is_empty() {
            self.waiving = None;
            let text = match (self.scope, self.filter, report.rows.is_empty()) {
                (Scope::Selection, _, _) if selection.is_empty() => empty.idle.clone(),
                (_, Some(_), false) => {
                    "None of this kind; choose Every kind to see the rest".to_owned()
                }
                _ => empty.none.to_owned(),
            };
            return (None, hint(ui, &text, &report.coverage));
        }
        let views: Vec<IssueGroupView> = groups
            .iter()
            .map(|g| IssueGroupView {
                key: RowKey::of(&g.key),
                level: g.level,
                title: g.title.clone(),
                rows: g.rows.len(),
                open: self.is_open(g),
                fix: g.fix.as_ref().map(|f| f.label().to_owned()),
            })
            .collect();
        self.names(engine, report);
        let ctx = ui.ctx().clone();
        let suggested = if report.rows.iter().any(|r| !r.needs.is_empty()) {
            self.suggestions.get(&ctx, engine)
        } else {
            None
        };
        let switch_labels: Vec<Option<String>> = report
            .rows
            .iter()
            .map(|r| {
                (!r.needs.is_empty())
                    .then(|| suggested.as_deref().and_then(|s| s.first()))
                    .flatten()
                    .map(crate::fab_suggestions::switch_label)
            })
            .collect();
        let needs: Vec<String> = report
            .rows
            .iter()
            .map(|r| {
                r.needs
                    .iter()
                    .map(|n| n.text.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .collect();
        // The waive sent last frame: refused, the field stays with why;
        // applied, its row has left the list.
        if let Some(w) = self.waiving.as_mut().filter(|w| w.sent) {
            w.sent = false;
            match refusal::claim(&ctx, Origin::Field(kit::issues_list::reason_id())) {
                Some(why) => {
                    // A sentence under the field starts with a capital,
                    // though core words it after a code ("…: the
                    // fabricator states nothing about this…").
                    w.error = Some(capitalised(&why));
                    w.start = true;
                }
                None => self.waiving = None,
            }
        }
        let empty = Names {
            report: report.clone(),
            rows: Vec::new(),
            keys: Vec::new(),
        };
        let names = self.names.as_ref().unwrap_or(&empty);
        let at = |key: RowKey| {
            groups.iter().enumerate().find_map(|(g, group)| {
                let r = group
                    .rows
                    .iter()
                    .position(|&i| names.keys.get(i) == Some(&key))?;
                Some((g, r))
            })
        };
        let waiving_at = self.waiving.as_ref().and_then(|w| at(w.key));
        let listed = Listed {
            report,
            groups: &groups,
            views,
            names,
            open: &self.open,
            needs: &needs,
            switches: &switch_labels,
        };
        // What the fabricator does not state is accepted only with a reason.
        let unstated = self.waiving.as_ref().is_some_and(|w| {
            names
                .keys
                .iter()
                .position(|k| *k == w.key)
                .and_then(|i| names.report.rows.get(i))
                .is_some_and(unstated)
        });
        let reason = match (self.waiving.as_mut(), waiving_at) {
            (Some(w), Some((group, row))) => Some(Reason {
                group,
                row,
                text: &mut w.text,
                error: w.error.as_deref(),
                required: engine.waiver_reason_required() || unstated,
                start: w.start,
            }),
            _ => None,
        };
        let out = kit::issues_list::issues_list(
            ui,
            egui::Id::unique("issues-list"),
            height,
            &listed,
            Waived {
                rows: waived_rows,
                open: !self.toggled.contains(WAIVED_FOLD),
            },
            reason,
        );
        let keys = names.keys.clone();
        if waiving_at.is_none() {
            // Its row is gone (fixed, or filtered out): the waive ends.
            self.waiving = None;
        }
        if let Some(w) = self.waiving.as_mut() {
            w.start = false;
        }
        // The open row menu, about the row it opened on; a row gone from
        // the list closes it.
        let menu_row = self
            .menu
            .target()
            .and_then(|key| report.rows.iter().find(|r| row_key(r) == *key));
        let rows = menu_row.map(row_menu).unwrap_or_default();
        if let Some(crate::context_menu::Run::Act(act)) = self.menu.show(&ctx, &rows)
            && let Some(row) = menu_row
        {
            let asked = match act {
                RowAct::Locate => Some(self.show(row)),
                RowAct::Fix => fix(row).map(Request::Fix),
            };
            return (asked, out.height);
        }
        let mut request = None;
        for event in out.events {
            if !current
                && !matches!(
                    event,
                    IssueListEvent::Group(_)
                        | IssueListEvent::WaivedFold
                        | IssueListEvent::Row {
                            action: RowAction::Toggle,
                            ..
                        }
                )
            {
                continue;
            }
            // A row that needs more of the profile: its Fix is the switch.
            if let IssueListEvent::Row {
                group,
                row,
                action: RowAction::Fix,
            } = &event
                && let Some(issue) = groups
                    .get(*group)
                    .and_then(|g| g.rows.get(*row))
                    .and_then(|i| report.rows.get(*i))
                && !issue.needs.is_empty()
            {
                request = request
                    .or_else(|| switch(issue, engine, suggested.as_deref()).map(Request::Fix));
                continue;
            }
            let asked = self.on_event(&ctx, event, report, &groups, &keys, waiving_at, &waived);
            request = request.or(asked);
        }
        (request, out.height)
    }

    /// Act on one list event.
    #[allow(clippy::too_many_arguments)]
    fn on_event(
        &mut self,
        ctx: &egui::Context,
        event: IssueListEvent,
        report: &IssueReport,
        groups: &[Group],
        keys: &[RowKey],
        waiving_at: Option<(usize, usize)>,
        waived: &WaivedRows,
    ) -> Option<Request> {
        let index = |g: usize, r: usize| groups.get(g).and_then(|group| group.rows.get(r)).copied();
        match event {
            IssueListEvent::Group(g) => {
                let key = &groups.get(g)?.key;
                if !self.toggled.remove(key) {
                    self.toggled.insert(key.clone());
                }
                None
            }
            IssueListEvent::WaivedFold => {
                if !self.toggled.remove(WAIVED_FOLD) {
                    self.toggled.insert(WAIVED_FOLD.to_owned());
                }
                None
            }
            IssueListEvent::GroupFix(g) => groups.get(g)?.fix.clone().map(Request::Fix),
            IssueListEvent::Restore(i) => {
                let key = waived.keys.get(i)?.clone();
                Some(Request::Fix(Fix::Apply {
                    label: "Restore",
                    done: "Restored the finding to the list",
                    operation: Box::new(Operation::Fabrication(FabricationCommand::Unwaive {
                        key,
                    })),
                }))
            }
            IssueListEvent::Cancel => {
                self.waiving = None;
                None
            }
            IssueListEvent::Commit => {
                let (g, r) = waiving_at?;
                let row = report.rows.get(index(g, r)?)?;
                let w = self.waiving.as_mut()?;
                w.sent = true;
                // A refusal (a required reason left empty) comes back to
                // the field, not a toast.
                refusal::mark(ctx, Origin::Field(kit::issues_list::reason_id()));
                Some(Request::Fix(Fix::Apply {
                    label: "Waive",
                    done: "Waived; it is listed under Waived",
                    operation: Box::new(Operation::Fabrication(FabricationCommand::Waive {
                        keys: waiver_keys(row),
                        reason: w.text.trim().to_owned(),
                        profile: None,
                    })),
                }))
            }
            IssueListEvent::Row { group, row, action } => {
                let i = index(group, row)?;
                let issue = report.rows.get(i)?;
                match action {
                    RowAction::Menu(at) => {
                        self.menu.open(at, row_key(issue));
                        // It draws from the next frame.
                        ctx.request_repaint();
                        None
                    }
                    RowAction::Toggle => {
                        let key = *keys.get(i)?;
                        if !self.open.remove(&key) {
                            self.open.insert(key);
                        }
                        None
                    }
                    RowAction::Help => Some(Request::Help {
                        code: issue.finding.code,
                        fix: fix(issue),
                    }),
                    RowAction::Fix => fix(issue).map(Request::Fix),
                    RowAction::Waive => {
                        self.waiving = Some(Waiving {
                            key: *keys.get(i)?,
                            text: String::new(),
                            error: None,
                            start: true,
                            sent: false,
                        });
                        None
                    }
                    RowAction::Object(object) => {
                        let refs: Vec<ObjectRef> =
                            issue.objects().copied().skip(object).take(1).collect();
                        Some(Request::Locate {
                            pin_mux: pin_mux_target(&issue.finding.code, &refs),
                            refs,
                            area: issue.area,
                        })
                    }
                    RowAction::Locate => Some(self.show(issue)),
                }
            }
        }
    }

    /// Show `row` on the canvas: remember it for the pill and locate it.
    fn show(&mut self, row: &IssueRow) -> Request {
        self.shown = Some(Shown {
            key: row_key(row),
            title: row.title.clone(),
            level: row.severity.into(),
        });
        let refs: Vec<ObjectRef> = row.objects().copied().collect();
        Request::Locate {
            pin_mux: pin_mux_target(&row.finding.code, &refs),
            refs,
            area: row.area,
        }
    }

    /// The "Showing: …" pill at the top of the canvas for the issue located
    /// last, with ‹ › to step through the listed issues and × to end it.
    /// It ends by itself once the issue is gone.
    pub fn pill(
        &mut self,
        ui: &mut Ui,
        canvas: Rect,
        engine: &Engine,
        workspace: Workspace,
        selection: &[ObjectRef],
    ) -> Option<Request> {
        let shown = self.shown.clone()?;
        let answer = self.listed(engine, workspace, selection);
        let Some(report) = answer.report() else {
            self.shown = None;
            return None;
        };
        if !self.has_current_report(engine) {
            return None;
        }
        let order = flat(&groups(report, self.filter));
        let Some(at) = order
            .iter()
            .position(|&i| row_key(&report.rows[i]) == shown.key)
        else {
            self.shown = None;
            return None;
        };
        let t = Tokens::get();
        let text = crate::refusal::clip(
            &format!("Showing: {}", shown.title),
            sparksmith_core::issues::MAX_TITLE,
        );
        // The pill takes the width it is given, so the row is sized from
        // the text: ‹, the glyph, the text, ×, › and their padding.
        let text_width = ui
            .painter()
            .layout_no_wrap(
                text.clone(),
                egui::FontId::proportional(t.font_label),
                t.text,
            )
            .size()
            .x;
        // Centred on the canvas, but kept left of the badge's corner.
        let left = canvas.left() + t.space_8;
        let right = (canvas.right() - t.space_8 - BADGE_RESERVE).max(left);
        let width = (text_width + PILL_CHROME).min(right - left).max(0.0);
        let x = (canvas.center().x - width / 2.0).clamp(left, (right - width).max(left));
        let rect = Rect::from_min_size(
            pos2(x, canvas.top() + t.space_8),
            vec2(width, t.control_height + t.space_8),
        );
        // ‹ and › keep fixed slots at the ends; the pill takes the middle.
        let arrow = t.control_height;
        let slot = |left: f32, right: f32, align: Align| {
            UiBuilder::new()
                .max_rect(Rect::from_min_max(
                    pos2(left, rect.top()),
                    pos2(right.max(left), rect.bottom()),
                ))
                .layout(Layout::left_to_right(Align::Center).with_main_align(align))
        };
        let mut step = None;
        let mut previous = ui.new_child(slot(rect.left(), rect.left() + arrow, Align::Min));
        if ui_kit::button(&mut previous, "‹", ui_kit::Button::Enabled(at > 0))
            .on_hover_text("Previous issue")
            .clicked()
        {
            step = at.checked_sub(1);
        }
        let mut middle = ui.new_child(slot(
            rect.left() + arrow + t.space_4,
            rect.right() - arrow - t.space_4,
            Align::Min,
        ));
        let pill = kit::pill(&mut middle, Some(shown.level), &text);
        let mut next = ui.new_child(slot(rect.right() - arrow, rect.right(), Align::Max));
        if ui_kit::button(
            &mut next,
            "›",
            ui_kit::Button::Enabled(at + 1 < order.len()),
        )
        .on_hover_text("Next issue")
        .clicked()
        {
            step = Some(at + 1).filter(|n| *n < order.len());
        }
        if pill.closed {
            self.shown = None;
            return None;
        }
        let report = report.clone();
        if let Some(next) = step.and_then(|n| order.get(n)) {
            return Some(self.show(&report.rows[*next]));
        }
        pill.clicked.then(|| self.show(&report.rows[order[at]]))
    }

    /// Counts for the canvas badge and ribbon Issues toggle: workspace counts
    /// plus any blocking errors in other workspaces (e.g. Schematic errors
    /// when viewing PCB) so the error badge reconciles with Production check
    /// (Beta.2 QA S1-10).
    fn badge_counts(
        &mut self,
        engine: &Engine,
        workspace: Workspace,
    ) -> Option<(IssueCounts, bool)> {
        let whole = self.whole(engine);
        let answer = self.area.get(
            engine,
            &whole,
            IssueScope::Area {
                area: area(workspace),
            },
        );
        let report = answer.report()?;
        let mut counts = report.counts;
        let elsewhere_blocking: usize = report.elsewhere.iter().map(|a| a.blocking).sum();
        counts.error = counts.error.saturating_add(elsewhere_blocking);
        let checking = !self.has_current_report(engine);
        Some((counts, checking))
    }

    /// Non-blocking live issue counts for the collapsed Inspector expand pill.
    pub fn pill_counts(&mut self, engine: &Engine, workspace: Workspace) -> Option<IssueCounts> {
        self.badge_counts(engine, workspace)
            .map(|(counts, _)| counts)
    }

    /// The canvas count badge, top right: the workspace's counts (with
    /// project-wide blocking errors included so it never undercounts
    /// Production), To do hidden while errors exist. A click expands or
    /// collapses Issues. It is left out while nothing is counted or nothing is
    /// open. Returns where it is drawn.
    pub fn badge(
        &mut self,
        ui: &mut Ui,
        canvas: Rect,
        engine: &Engine,
        workspace: Workspace,
    ) -> Option<Rect> {
        // Deduplicate counters: when the Issues card is already expanded in
        // the right sidebar (and the ribbon toggle also displays counts), do
        // not paint a third identical counter pill over the canvas.
        if self.expanded {
            return None;
        }
        let (counts, checking) = self.badge_counts(engine, workspace)?;
        if counts.error + counts.warning + counts.to_do == 0 {
            return None;
        }
        let t = Tokens::get();
        let rect = Rect::from_min_max(
            pos2(canvas.left(), canvas.top() + t.space_8),
            pos2(
                canvas.right() - t.space_8,
                canvas.top() + t.space_8 + t.control_height,
            ),
        );
        let mut child = ui.new_child(
            UiBuilder::new()
                .max_rect(rect)
                .layout(Layout::right_to_left(Align::Min)),
        );
        let badge = kit::count_badge(&mut child, &counts, true);
        if badge.clicked() {
            self.toggle();
        }
        let rect = if checking {
            badge.rect.union(child.label(CHECKING_CHANGES).rect)
        } else {
            badge.rect
        };
        Some(rect)
    }

    /// The ribbon's Issues toggle: the workspace's counts (including
    /// project-wide blocking errors so it matches Production check), lit while
    /// the card is expanded.
    pub fn ribbon_toggle(
        &mut self,
        engine: &Engine,
        workspace: Workspace,
    ) -> crate::shell::IssuesToggle {
        match self.badge_counts(engine, workspace) {
            Some((counts, checking)) => crate::shell::IssuesToggle {
                checking,
                counts: Some(counts),
                expanded: self.expanded,
            },
            None => {
                let summary = self.summary(engine, workspace);
                crate::shell::IssuesToggle {
                    checking: summary.checking_changes(),
                    counts: None,
                    expanded: self.expanded,
                }
            }
        }
    }

    /// The Browser's severity dots, from every issue of the project.
    pub fn badges(&mut self, engine: &Engine) -> Arc<Badges> {
        let Some(Answer::Report(report)) = self.whole(engine) else {
            return Arc::new(Badges::default());
        };
        let at = crate::issue_reports::view_key(&report, engine);
        if let Some((key, badges)) = &self.badges
            && *key == at
        {
            return badges.clone();
        }
        let badges = Arc::new(Badges::of(engine, &report));
        self.badges = Some((at, badges.clone()));
        badges
    }
}

/// A hint in the card's body (empty or refused); returns its height.
fn hint(ui: &mut Ui, title: &str, detail: &str) -> f32 {
    let t = Tokens::get();
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(t.space_4 as i8, 0))
        .show(ui, |ui| kit::hint(ui, title, detail))
        .response
        .rect
        .height()
}

/// What the Issues list reads: the report's rows in their groups, with the
/// object names and keys computed once per report.
struct Listed<'a> {
    report: &'a IssueReport,
    groups: &'a [Group],
    views: Vec<IssueGroupView>,
    names: &'a Names,
    open: &'a BTreeSet<RowKey>,
    /// Each row's needs of the fab profile, in core's words ("" for none).
    needs: &'a [String],
    /// Each row's "Switch to …", when a profile allows what it needs.
    switches: &'a [Option<String>],
}

/// The detail of a row the list cannot find (never shown).
static NO_DETAIL: sparksmith_core::issues::IssueDetail = sparksmith_core::issues::IssueDetail {
    cause: None,
    fix: None,
};

impl Listed<'_> {
    fn index(&self, group: usize, row: usize) -> Option<usize> {
        self.groups.get(group)?.rows.get(row).copied()
    }

    fn issue(&self, group: usize, row: usize) -> Option<(usize, &IssueRow)> {
        let i = self.index(group, row)?;
        Some((i, self.report.rows.get(i)?))
    }
}

impl IssueSource for Listed<'_> {
    fn groups(&self) -> &[IssueGroupView] {
        &self.views
    }

    fn key(&self, group: usize, row: usize) -> RowKey {
        self.index(group, row)
            .and_then(|i| self.names.keys.get(i).copied())
            .unwrap_or_default()
    }

    fn title(&self, group: usize, row: usize) -> &str {
        self.issue(group, row).map_or("", |(_, r)| r.title.as_str())
    }

    fn disclosed(&self, group: usize, row: usize) -> Option<bool> {
        let (i, issue) = self.issue(group, row)?;
        let objects = self.names.rows.get(i).is_some_and(|n| !n.is_empty());
        (issue.detail.cause.is_some()
            || issue.detail.fix.is_some()
            || !issue.needs.is_empty()
            || objects)
            .then(|| self.open.contains(&self.key(group, row)))
    }

    fn row(&self, group: usize, row: usize) -> IssueRowView<'_> {
        let Some((i, issue)) = self.issue(group, row) else {
            return IssueRowView {
                level: Level::Info,
                title: "",
                count: 0,
                fix: None,
                waive: false,
                detail: &NO_DETAIL,
                needs: "",
                objects: &[],
            };
        };
        let group_fix = self.groups.get(group).is_some_and(|g| g.fix.is_some());
        IssueRowView {
            level: issue.severity.into(),
            title: &issue.title,
            count: issue.findings(),
            fix: if !issue.needs.is_empty() {
                self.switches.get(i).and_then(|s| s.as_deref())
            } else if group_fix {
                None
            } else {
                fix(issue).map(|f| static_label(&f))
            },
            waive: waivable(issue),
            detail: &issue.detail,
            needs: self.needs.get(i).map_or("", String::as_str),
            objects: self.names.rows.get(i).map_or(&[], Vec::as_slice),
        }
    }
}

/// The Issues scope dropdown's choices in `workspace`. In the Component
/// workspace the area scope holds every component of the project, and the
/// selection scope is the open component (its definitions, [`selection`]),
/// so they say so (Beta.2 QA BUG-S5-13: "Component only" listed other
/// components' issues).
pub fn scope_labels(workspace: Workspace) -> [(Scope, String); 3] {
    let (area, selection) = match workspace {
        Workspace::Part => ("All components".to_owned(), "This component".to_owned()),
        Workspace::Schematic | Workspace::Pcb => (
            format!("{} only", workspace.label()),
            "Selection".to_owned(),
        ),
    };
    [
        (Scope::Workspace, area),
        (Scope::All, "Whole project".to_owned()),
        (Scope::Selection, selection),
    ]
}

/// The objects of the Component or Schematic editor's selection, for the
/// Selection scope (the PCB's is its whole selected group).
pub fn selection(
    workspace: Workspace,
    part: Option<DefinitionId>,
    instance: Option<Id>,
    net: Option<Id>,
    items: Vec<ObjectRef>,
) -> Vec<ObjectRef> {
    let mut out = Vec::new();
    match workspace {
        Workspace::Part => out.extend(part.map(|id| ObjectRef::Definition { id })),
        Workspace::Schematic | Workspace::Pcb => {
            out.extend(instance.map(|id| ObjectRef::Instance { id }));
            out.extend(net.map(|id| ObjectRef::Net { id }));
            // The schematic's labels, sheet symbols and sheet pins.
            out.extend(items);
        }
    }
    out
}

/// Every finding of a report with its full text, for Copy report: each row
/// as its marker and title, then every raw finding it holds.
pub fn report_text(report: &IssueReport) -> String {
    let mut out = String::new();
    for row in &report.rows {
        let level = Level::from(row.severity);
        out.push_str(&format!("{} {}\n", level.marker(), row.title));
        for finding in std::iter::once(&row.finding).chain(&row.also) {
            out.push_str(&format!("    {}: {}\n", finding.code, finding.message));
        }
    }
    out.push_str(&format!(
        "{}. {}\n",
        kit::issues::counts_words(&report.counts, true, true),
        report.coverage
    ));
    out
}

/// The editors locate targets, one per workspace.
pub struct Editors<'a> {
    pub part: &'a mut dyn Locate,
    pub schematic: &'a mut dyn Locate,
    pub pcb: &'a mut dyn Locate,
}

/// Locate `refs` in the workspace that shows them: `preferred` (the
/// issue's area) first, then the others. Returns the workspace that showed
/// them, which the app makes active; `None` when none could.
pub fn route(
    editors: &mut Editors<'_>,
    engine: &Engine,
    refs: &[ObjectRef],
    preferred: Workspace,
) -> Option<Workspace> {
    if refs.is_empty() {
        return None;
    }
    let order =
        std::iter::once(preferred).chain(Workspace::ALL.into_iter().filter(|w| *w != preferred));
    for workspace in order {
        let target: &mut dyn Locate = match workspace {
            Workspace::Part => &mut *editors.part,
            Workspace::Schematic => &mut *editors.schematic,
            Workspace::Pcb => &mut *editors.pcb,
        };
        if target.locate(engine, refs) {
            return Some(workspace);
        }
    }
    None
}

/// The component lineage that owns each draft definition (its symbol,
/// package, footprint, binding and Parts), and every published component
/// and Part.
fn owners(engine: &Engine) -> BTreeMap<DefinitionId, DefinitionId> {
    let drafts = engine.drafts();
    let library = &engine.project().library;
    let mut out = BTreeMap::new();
    for component in library.latest_components() {
        out.insert(component.id, component.id);
    }
    for part in library.latest_parts() {
        out.insert(part.id, part.definition.component.id);
    }
    for draft in &drafts.items {
        match &draft.definition {
            Definition::Component(_) => {
                out.insert(draft.id, draft.id);
                if let Some(set) = crate::part_editor::WorkingSet::find(drafts, Some(draft.id))
                    .filter(|set| set.ids.component == draft.id)
                {
                    for id in set.ids.all() {
                        out.insert(id, draft.id);
                    }
                }
            }
            Definition::Part(part) => {
                out.insert(draft.id, part.component.id);
            }
            _ => {}
        }
    }
    out
}

/// The instance an object belongs to, if any.
fn instance_of(engine: &Engine, object: &ObjectRef) -> Option<Id> {
    match *object {
        ObjectRef::Instance { id }
        | ObjectRef::Pad { instance: id, .. }
        | ObjectRef::PadVia { instance: id, .. }
        | ObjectRef::Unit { instance: id, .. }
        | ObjectRef::Property { instance: id, .. } => Some(id),
        ObjectRef::Terminal { endpoint } => Some(endpoint.instance),
        ObjectRef::Occurrence { id } => engine.project().occurrence(id).map(|o| o.instance),
        _ => None,
    }
}

/// One Browser row's issue mark: the most severe issue on the object, its
/// title and how many issues it has.
#[derive(Clone, Debug, PartialEq)]
pub struct Badge {
    pub level: Level,
    pub title: String,
    pub count: usize,
}

impl Badge {
    /// The row's hover text.
    pub fn tip(&self) -> String {
        match self.count {
            0 | 1 => self.title.clone(),
            n => format!("{} · and {} more", self.title, n - 1),
        }
    }
}

/// The Browser's issue marks by object.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Badges {
    pub components: BTreeMap<DefinitionId, Badge>,
    pub instances: BTreeMap<Id, Badge>,
    pub placements: BTreeMap<Id, Badge>,
    pub nets: BTreeMap<Id, Badge>,
    pub tracks: BTreeMap<Id, Badge>,
    pub board: Option<Badge>,
}

fn mark<K: Ord>(map: &mut BTreeMap<K, Badge>, key: K, row: &IssueRow) {
    note(
        map.entry(key).or_insert_with(|| Badge {
            level: Level::Ok,
            title: String::new(),
            count: 0,
        }),
        row,
    );
}

fn note(badge: &mut Badge, row: &IssueRow) {
    let level = Level::from(row.severity);
    if badge.count == 0 || level < badge.level {
        badge.level = level;
        badge.title = row.title.clone();
    }
    badge.count += 1;
}

impl Badges {
    /// Every row marks each object it refers to once: Component rows their
    /// component, Schematic rows their instances, Board rows their
    /// placements and the board; nets and tracks from any row.
    pub fn of(engine: &Engine, report: &IssueReport) -> Self {
        let owners = owners(engine);
        let mut out = Self::default();
        for row in &report.rows {
            let mut components = BTreeSet::new();
            let mut instances = BTreeSet::new();
            let mut nets = BTreeSet::new();
            let mut tracks = BTreeSet::new();
            for object in row.objects() {
                match *object {
                    ObjectRef::Definition { id }
                    | ObjectRef::LibraryObject { definition: id, .. } => {
                        components.extend(owners.get(&id).copied());
                    }
                    ObjectRef::Net { id } => {
                        nets.insert(id);
                    }
                    ObjectRef::Track { id } => {
                        tracks.insert(id);
                    }
                    _ => {
                        instances.extend(instance_of(engine, object));
                    }
                }
            }
            match row.area {
                IssueArea::Component => {
                    for id in components {
                        mark(&mut out.components, id, row);
                    }
                }
                IssueArea::Schematic => {
                    for id in instances {
                        mark(&mut out.instances, id, row);
                    }
                }
                IssueArea::Board => {
                    for id in instances {
                        mark(&mut out.placements, id, row);
                    }
                    note(
                        out.board.get_or_insert_with(|| Badge {
                            level: Level::Ok,
                            title: String::new(),
                            count: 0,
                        }),
                        row,
                    );
                }
            }
            for id in nets {
                mark(&mut out.nets, id, row);
            }
            for id in tracks {
                mark(&mut out.tracks, id, row);
            }
        }
        out
    }
}

#[cfg(test)]
#[path = "issues_tests.rs"]
mod tests;

/// `text` with its first letter in upper case.
fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
