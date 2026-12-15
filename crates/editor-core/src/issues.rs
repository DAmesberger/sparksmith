//! `project.issues`: the one list of document findings that the Issues
//! surface, the CLI and MCP all show (docs/sidebar-ia.md).
//!
//! Core decides each finding's severity, its group and its wording, so every
//! transport shows the same titles. Presentation (folding, filters, Fix
//! launchers, locate) belongs to the host; it never changes a count, drops
//! an [`ObjectRef`] or loses the raw finding text.
//!
//! [`report`] collects from the existing rule owners (`completeness` for
//! drafts and instances, `erc`, `layout`), merges same-cause findings into
//! one row ([`IssueRow::also`]) and gives each row its severity, group and
//! title ([`rules`]).
pub mod incremental;
mod merge;
mod names;
mod rules;
pub mod style;
#[cfg(test)]
mod tests;

pub use crate::diagnostics::KNOWN_CODES;
pub use rules::group_title;

/// Authoritative severity of one finding under `project`.
pub fn finding_severity(project: &Project, finding: &Finding) -> Severity {
    rules::severity(project, finding)
}

use crate::completeness;
use crate::diagnostics::{Finding, ObjectRef, Result, Stage};
use crate::erc;
use crate::layout;
use crate::library::Drafts;
use crate::model::Project;
use crate::model::production::Acceptance;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The longest issue title, in characters. Titles are designed for about 56
/// characters at the smallest supported column width and clipped there.
pub const MAX_TITLE: usize = crate::diagnostics::MAX_LINE;

pub use crate::diagnostics::Severity;

/// The part of the project an issue belongs to. Each desktop workspace shows
/// one area by default.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum IssueArea {
    /// Component drafts and published definitions (Component workspace).
    Component,
    /// Instances, wires, nets and purchasing (Schematic workspace).
    Schematic,
    /// Placements, copper and board rules (PCB workspace).
    Board,
}

/// Which issues a report lists. Counts in [`IssueReport::elsewhere`] always
/// cover the areas the scope leaves out.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum IssueScope {
    /// Every area.
    All,
    /// One area, such as the active workspace's.
    Area { area: IssueArea },
    /// Issues that refer to at least one of these objects (any number:
    /// a selection of a whole board is matched by lookup).
    Selection { objects: Vec<ObjectRef> },
}

/// The fold key of a row: rows with equal `code` and `key` share one group
/// header. `code` is the finding's rule code; `key` separates groups of one
/// rule (for example one net or one pair of placements).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
pub struct IssueGroup {
    pub code: String,
    pub key: String,
    /// The group header, such as "Clearance" or "Unrouted connections"; at
    /// most [`MAX_TITLE`] characters and in the [`style`] rules.
    pub title: String,
}

/// Details on demand under a row.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IssueDetail {
    /// One sentence: why this is a problem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// An imperative: what resolves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// One issue: a finding with the severity, group and wording core gives it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct IssueRow {
    pub severity: Severity,
    pub area: IssueArea,
    pub group: IssueGroup,
    /// One line naming objects by their user names, at most [`MAX_TITLE`]
    /// characters, never IDs, codes or debug text ([`style::check`]).
    pub title: String,
    #[serde(default)]
    pub detail: IssueDetail,
    /// The underlying finding, unchanged: its code, raw message, every
    /// object it refers to (both sides of a same-cause pair) and the stage
    /// it blocks. Copy report and Messages show this text.
    pub finding: Finding,
    /// Findings of the same cause merged into this row, unchanged: the
    /// other side of a pair (a package terminal without a pad beside the
    /// pad without a terminal), the other pads of one clearance pair or one
    /// net, or the other instances of one shared Part. Nothing is dropped:
    /// Copy report lists these too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<Finding>,
    /// What the board needs of its fab profile for this row to clear, when
    /// its findings break the profile's own rules: the tightest measurement
    /// of each rule, with the profile's limit and source. A row with needs
    /// is resolved by a profile that allows them
    /// (`fabrication.profile_suggestions`) or by changing the design, not
    /// by a waiver.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<crate::rules::requirement::Needed>,
}

impl IssueRow {
    /// The stage this issue blocks, if any. An issue that blocks a stage is
    /// always [`Severity::Error`].
    pub fn blocks(&self) -> Option<Stage> {
        self.finding
            .blocks
            .or_else(|| self.also.iter().find_map(|f| f.blocks))
    }
    /// Every object the row refers to: the primary finding's, then the
    /// merged findings'.
    pub fn objects(&self) -> impl Iterator<Item = &ObjectRef> {
        std::iter::once(&self.finding)
            .chain(&self.also)
            .flat_map(|f| f.objects.iter())
    }
    /// The number of findings in this row.
    pub fn findings(&self) -> usize {
        1 + self.also.len()
    }
}

/// Issue counts by severity.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IssueCounts {
    pub error: usize,
    pub warning: usize,
    pub to_do: usize,
    pub info: usize,
}

/// Blocking issues in an area the scope did not list, so a blocker is never
/// out of sight ("Component: 2 block publishing").
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct AreaCount {
    pub area: IssueArea,
    pub counts: IssueCounts,
    /// How many of those block a stage.
    pub blocking: usize,
}

/// The answer to `project.issues`: every issue in scope, uncapped, most
/// severe first and grouped by [`IssueGroup`].
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct IssueReport {
    pub rows: Vec<IssueRow>,
    /// The counts of `rows`.
    pub counts: IssueCounts,
    /// Areas outside the scope that hold issues.
    #[serde(default)]
    pub elsewhere: Vec<AreaCount>,
    /// What the checks cover, for the footer, with the clearance in force
    /// and where it comes from ("… (track to track 0.127 mm, JLCPCB
    /// 2-layer)"), or that none is checked without a fab profile.
    #[serde(default)]
    pub coverage: String,
}

/// Every issue of the project and its drafts in `scope`: the publish
/// findings and drawing lint of every draft (Component), the completeness,
/// purchasing and electrical findings of every instance (Schematic) and the
/// board checks (Board). Rows are uncapped and sorted most severe first,
/// grouped by [`IssueGroup`].
/// `settings` are the host's values for limits the project leaves open.
/// Reads the context current on this thread, as every check does: the
/// engine's own report enters its context ([`crate::Engine::issue_report`]).
pub fn report(
    project: &Project,
    drafts: &Drafts,
    scope: &IssueScope,
    settings: &layout::CheckSettings,
) -> Result<IssueReport> {
    report_on(
        project,
        drafts,
        scope,
        &layout::CopperGraph::of(project),
        settings,
    )
}

/// [`report`] with `graph`, the copper graph of `project` (the engine's
/// per-revision one).
pub fn report_on(
    project: &Project,
    drafts: &Drafts,
    scope: &IssueScope,
    graph: &layout::CopperGraph,
    settings: &layout::CheckSettings,
) -> Result<IssueReport> {
    report_in(project, drafts, scope, graph, settings)
}

/// Finding codes that block export and cannot be waived (a waiver accepts a
/// design rule that is not kept, never a short nor files that would not be
/// the design; founder decision, 24 November 2026): copper of two nets that
/// touches, stale or unfilled fills, an outline that is not a valid one, a
/// part without a footprint or that does not resolve, an unrouted
/// connection or a part not on the board (a waiver would make an
/// unfinished board look finished and export it as if complete: route it,
/// place it; a part to leave unassembled is placed and Not fitted in a
/// variant), a lost or inexact dimension
/// reference (docs/board-sketch-references.md §5.5) and a loop through
/// positions between the board and its linked design. A broken assembly
/// reference blocks only publishing to the linked design
/// (docs/architecture/board-interface.md, "Findings").
pub const NO_WAIVER: &[&str] = &[
    crate::diagnostics::FindingCode::BoardCheckLimit.as_str(),
    "board.unrouted",
    "board.unplaced",
    layout::dimensions::REFERENCE_LOST,
    layout::dimensions::REFERENCE_INEXACT,
    crate::interface::findings::ASSEMBLY_CYCLE,
    "rules.no_fab_profile",
    // Violations a fill's audit found but does not list: a waiver could
    // not say which copper it accepts.
    layout::fill::CLEARANCE_UNLISTED,
    // The files cannot hold the design: no drill file routes the slot, and
    // milled on the profile it would be unplated.
    SLOT_UNROUTABLE,
    // Copper of two nets that touches is a short, not a gap to accept.
    crate::diagnostics::FindingCode::BoardOverlap.as_str(),
    crate::diagnostics::FindingCode::FillOverlap.as_str(),
    // The same short, told by the tie between the two nets: a second place
    // they meet, or copper on the bridge that joins them.
    crate::diagnostics::FindingCode::TieSecondJoin.as_str(),
    crate::diagnostics::FindingCode::TieBridgeContact.as_str(),
    // The files would hold something else than the design: copper computed
    // for another board or none, the last outline that was one board, a
    // part without its lands.
    crate::diagnostics::FindingCode::FillStale.as_str(),
    "fabrication.fill_unfilled",
    layout::outline::SHAPE_UNSOLVED,
    layout::outline::SHAPE_OPEN,
    layout::outline::SHAPE_INVALID,
    "fabrication.no_footprint",
    crate::diagnostics::FindingCode::InstanceCheckFailed.as_str(),
    // The fabricator does not make it, whoever accepts it.
    layout::via_fill::NOT_MADE,
];

/// Findings a waiver accepts only with a reason, whatever Settings say: the
/// fabricator states nothing, so the reason is all there is.
pub const NEEDS_REASON: &[&str] = &[layout::via_fill::NOT_STATED];

/// A plated board slot the drill file cannot route (not a straight slot
/// with round ends), with the slot's feature id after a dot. The only
/// other file that could hold the slot is the profile, which is unplated,
/// so `fabrication::generate` refuses such a board.
pub const SLOT_UNROUTABLE: &str = "fabrication.slot_unroutable";

/// Whether a finding of `code` may be waived: neither it nor the code it is
/// a numbered instance of (`fabrication.slot_unroutable.3`) is in
/// [`NO_WAIVER`]. A saved waiver of one that may not is ignored.
pub fn can_waive(code: &str) -> bool {
    !NO_WAIVER.iter().any(|no| {
        code.strip_prefix(no)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// Every raw finding, with its own severity and wording, including findings
/// waived for production. Production checks must gate and match waivers by
/// individual identity before any display grouping can combine findings.
pub(crate) fn production_rows(
    project: &Project,
    drafts: &Drafts,
    settings: &layout::CheckSettings,
) -> Result<Vec<IssueRow>> {
    let names = names::Names::new(project, drafts);
    let graph = layout::CopperGraph::of(project);
    Ok(collect(project, drafts, &graph, settings)?
        .into_iter()
        .flat_map(|(area, findings)| findings.into_iter().map(move |finding| (area, finding)))
        .map(|(area, finding)| row(&names, area, vec![finding]))
        .collect())
}

fn report_in(
    project: &Project,
    drafts: &Drafts,
    scope: &IssueScope,
    graph: &layout::CopperGraph,
    settings: &layout::CheckSettings,
) -> Result<IssueReport> {
    Ok(assemble(
        project,
        drafts,
        collect(project, drafts, graph, settings)?,
        scope,
        &|_| None,
    ))
}

/// What the project's waivers say of a finding.
fn acceptance<'a>(project: &'a Project, finding: &Finding) -> Acceptance<'a> {
    project.production.acceptance(
        &crate::model::production::waiver_key(&finding.code, &finding.objects),
        &finding.measured,
        || {
            waived_subject(
                project,
                &finding.code,
                &finding.objects,
                finding.requirement.as_ref(),
            )
        },
    )
}

/// What a finding of `code` about `objects` is of, as a waiver of it keeps
/// it.
pub(crate) fn waived_subject(
    project: &Project,
    code: &str,
    objects: &[ObjectRef],
    requirement: Option<&crate::diagnostics::Requirement>,
) -> crate::model::production::Subject {
    crate::model::production::Subject {
        footprints: crate::instances::pad_footprints(project, objects),
        given_for: layout::via_fill::given_for(project, code, objects, requirement),
    }
}

/// What the board's profile does not state that `finding` is about.
pub(crate) fn not_stated(
    project: &Project,
    finding: &Finding,
) -> Option<crate::rules::requirement::Needed> {
    let profile = project.rules.profile.as_ref();
    crate::rules::requirement::not_stated(finding.requirement.as_ref()?, profile)
}

/// Whether only another profile or another design clears `finding`: it
/// breaks a limit its profile states.
pub(crate) fn needs_profile(project: &Project, finding: &Finding) -> bool {
    finding.requirement.is_some() && not_stated(project, finding).is_none()
}

/// The report of `scope` from every raw finding of the project, by area:
/// production waivers, same-cause merging, wording and order. The one way
/// findings become rows, whether every check ran or a state's report was
/// made from the last one's ([`incremental`]). `kept` may give an area's
/// rows from an earlier report whose findings, waivers and names that
/// area's rows read are unchanged; they are then used as they are.
fn assemble(
    project: &Project,
    drafts: &Drafts,
    areas: Vec<(IssueArea, Vec<Finding>)>,
    scope: &IssueScope,
    kept: &dyn Fn(IssueArea) -> Option<Vec<IssueRow>>,
) -> IssueReport {
    // Names are read only for rows made here.
    let names = std::cell::OnceCell::new();
    let names = || names.get_or_init(|| names::Names::new(project, drafts));
    let mut all = Vec::new();
    for (area, mut findings) in areas {
        if let Some(rows) = kept(area) {
            all.extend(rows);
            continue;
        }
        // A production waiver accepts only the exact finding it names.
        // Filter before grouping, so waiving the primary never hides its
        // unwaived siblings, and titles/counts describe only what remains.
        findings.retain(|finding| {
            project.production.is_default()
                || finding.blocks.is_some()
                || !can_waive(&finding.code)
                || !matches!(acceptance(project, finding), Acceptance::Holds(_))
        });
        let groups = match area {
            IssueArea::Component => merge::component(names(), findings),
            IssueArea::Schematic => merge::schematic(findings),
            IssueArea::Board => merge::board(findings),
        };
        all.extend(groups.into_iter().map(|merged| row(names(), area, merged)));
    }
    all.sort_by(|a, b| {
        (a.severity, a.area, &a.group.code, &a.group.key).cmp(&(
            b.severity,
            b.area,
            &b.group.code,
            &b.group.key,
        ))
    });
    let (rows, rest): (Vec<IssueRow>, Vec<IssueRow>) = all.into_iter().partition({
        let selected = Selected::of(scope);
        move |r| in_scope(r, scope, &selected)
    });
    IssueReport {
        counts: counts(rows.iter()),
        elsewhere: elsewhere(rest.iter(), scope),
        rows,
        coverage: coverage(scope, project),
    }
}

impl IssueReport {
    /// The report of `scope`, from `self`, the report of every area
    /// ([`IssueScope::All`]) of `project`: equal to [`report`] of `scope`
    /// on the same state, without running a check again. A host keeps one
    /// report per state and check settings and projects each view (an
    /// area, a selection, one object's slot) from it.
    pub fn scoped(&self, scope: &IssueScope, project: &Project) -> IssueReport {
        let selected = Selected::of(scope);
        let (rows, rest): (Vec<&IssueRow>, Vec<&IssueRow>) = self
            .rows
            .iter()
            .partition(|r| in_scope(r, scope, &selected));
        IssueReport {
            counts: counts(rows.iter().copied()),
            elsewhere: elsewhere(rest.into_iter(), scope),
            rows: rows.into_iter().cloned().collect(),
            coverage: coverage(scope, project),
        }
    }
}

/// The areas an area scope leaves out that hold issues, from the rows
/// outside it.
fn elsewhere<'a>(rest: impl Iterator<Item = &'a IssueRow>, scope: &IssueScope) -> Vec<AreaCount> {
    let mut elsewhere = Vec::new();
    if !matches!(scope, IssueScope::Area { .. }) {
        return elsewhere;
    }
    let rest: Vec<&IssueRow> = rest.collect();
    for area in [IssueArea::Component, IssueArea::Schematic, IssueArea::Board] {
        let outside: Vec<&IssueRow> = rest.iter().copied().filter(|r| r.area == area).collect();
        if !outside.is_empty() {
            elsewhere.push(AreaCount {
                area,
                counts: counts(outside.iter().copied()),
                blocking: outside.iter().filter(|r| r.blocks().is_some()).count(),
            });
        }
    }
    elsewhere
}

/// The user's name of each of `objects`, in order, as issue titles name
/// them ("R2 pad 1", "Track on N22", "Terminal ‘VOUT’"), capitalised. Hosts
/// show these as a row's object chips, so every transport names objects
/// with core's words and never with IDs.
pub fn object_names(project: &Project, drafts: &Drafts, objects: &[ObjectRef]) -> Vec<String> {
    let names = names::Names::new(project, drafts);
    objects
        .iter()
        .map(|object| crate::library::names::capitalised(&names.object(object)))
        .collect()
}

/// What the checks of a scope cover, for the footer. The board's
/// clearance is the project's effective rule with its source; without a
/// fab profile no clearance is checked (every limit is unset), and the
/// footer says so instead of naming a number.
fn coverage(scope: &IssueScope, project: &Project) -> String {
    match scope {
        IssueScope::Area {
            area: IssueArea::Component,
        } => "Publish checks and drawing lint of every draft".into(),
        IssueScope::Area {
            area: IssueArea::Schematic,
        } => "Completeness, purchasing and electrical rules".into(),
        IssueScope::Area {
            area: IssueArea::Board,
        } => board_coverage(project),
        IssueScope::All | IssueScope::Selection { .. } => {
            "Publish checks, completeness, electrical rules and board checks".into()
        }
    }
}

/// The board checks and the clearance rule they apply.
fn board_coverage(project: &Project) -> String {
    use crate::rules::{CopperObject, RuleKey};
    let rules = &project.rules;
    if rules.profile.is_none() {
        return "No fab profile, so no clearance is checked: choose one (Board › Rules); \
                connectivity, outline and courtyards are checked"
            .into();
    }
    let key = RuleKey::Clearance {
        a: CopperObject::Track,
        b: CopperObject::Track,
    };
    let track = rules
        .effective()
        .copper
        .clearance
        .get(CopperObject::Track, CopperObject::Track);
    format!(
        "Connectivity, outline, courtyards and clearances (track to track {} mm, {})",
        layout::limits::mm(track),
        rules.source_of(key).describe()
    )
}

fn counts<'a>(rows: impl Iterator<Item = &'a IssueRow>) -> IssueCounts {
    let mut counts = IssueCounts::default();
    for row in rows {
        let slot = match row.severity {
            Severity::Error => &mut counts.error,
            Severity::Warning => &mut counts.warning,
            Severity::ToDo => &mut counts.to_do,
            Severity::Info => &mut counts.info,
        };
        *slot = slot.saturating_add(1);
    }
    counts
}

/// One finding as an Issues row titles it: its severity and one line that
/// names objects (`project.issues`' wording, never the raw message).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FindingRow {
    pub severity: Severity,
    pub title: String,
    pub refs: Vec<ObjectRef>,
}

/// Each finding of `project` as an Issues row would title it, one row per
/// finding: the update review lists what an update adds and resolves in
/// the same words as Issues.
pub(crate) fn finding_rows(project: &Project, findings: &[Finding]) -> Vec<FindingRow> {
    let drafts = Drafts::default();
    let names = names::Names::new(project, &drafts);
    findings
        .iter()
        .map(|finding| FindingRow {
            severity: rules::severity(project, finding),
            title: rules::title(&names, &[finding]),
            refs: finding.objects.clone(),
        })
        .collect()
}

/// Whether a row is in scope. A selected instance also selects its pads,
/// terminals, units, properties and symbols; a selected definition its
/// local objects.
fn in_scope(row: &IssueRow, scope: &IssueScope, selected: &Selected) -> bool {
    match scope {
        IssueScope::All => true,
        IssueScope::Area { area } => row.area == *area,
        IssueScope::Selection { .. } => row.objects().any(|object| selected.covers(object)),
    }
}

/// A selection scope's objects, by lookup: an object is covered when it
/// is selected, or is a pad, unit, property or terminal of a selected
/// instance, or a local object of a selected definition.
#[derive(Default)]
struct Selected {
    objects: std::collections::HashSet<ObjectRef>,
    instances: std::collections::HashSet<crate::ids::Id>,
    definitions: std::collections::HashSet<crate::ids::DefinitionId>,
}

impl Selected {
    fn of(scope: &IssueScope) -> Self {
        let mut selected = Self::default();
        if let IssueScope::Selection { objects } = scope {
            for object in objects {
                selected.objects.insert(*object);
                match *object {
                    ObjectRef::Instance { id } => {
                        selected.instances.insert(id);
                    }
                    ObjectRef::Definition { id } => {
                        selected.definitions.insert(id);
                    }
                    _ => {}
                }
            }
        }
        selected
    }

    fn covers(&self, object: &ObjectRef) -> bool {
        if self.objects.contains(object) {
            return true;
        }
        match *object {
            ObjectRef::Pad { instance, .. }
            | ObjectRef::Unit { instance, .. }
            | ObjectRef::Property { instance, .. } => self.instances.contains(&instance),
            ObjectRef::Terminal { endpoint } => self.instances.contains(&endpoint.instance),
            ObjectRef::LibraryObject { definition, .. } => self.definitions.contains(&definition),
            _ => false,
        }
    }
}

/// One row from its findings, the first being the primary one.
fn row(names: &names::Names<'_>, area: IssueArea, merged: Vec<Finding>) -> IssueRow {
    let refs: Vec<&Finding> = merged.iter().collect();
    let title = rules::title(names, &refs);
    let mut findings = merged.into_iter();
    let finding = findings.next().unwrap_or_else(|| {
        Finding::new(
            crate::diagnostics::FindingCode::InstanceCheckFailed,
            "An issue lost its finding".into(),
            Vec::new(),
        )
    });
    let also: Vec<Finding> = findings.collect();
    let severity = std::iter::once(&finding)
        .chain(&also)
        .map(|f| rules::severity(names.project, f))
        .min()
        .unwrap_or(Severity::Info);
    let cause = rules::line_full(&finding.message);
    // A merged row's first message speaks for one finding only.
    let cause = (also.is_empty() && cause != title).then_some(cause);
    // A waiver that no longer accepts it is why the row is here.
    let lapsed = std::iter::once(&finding)
        .chain(&also)
        .filter(|f| can_waive(&f.code) && !needs_profile(names.project(), f))
        .find_map(|f| match acceptance(names.project(), f) {
            Acceptance::Lapsed(_, text) => Some(text),
            _ => None,
        });
    // What the fabricator's own pages disagree on, quoted; the sentence
    // once, as the finding's own words may already say it.
    let unstated = std::iter::once(&finding)
        .chain(&also)
        .find_map(|f| not_stated(names.project(), f))
        .map(
            |n| match cause.as_deref().is_some_and(|c| c.contains(&n.text)) {
                true => n.source,
                false => format!("{}: {}", n.text, n.source),
            },
        );
    let cause: Vec<String> = [lapsed, cause, unstated].into_iter().flatten().collect();
    let cause = (!cause.is_empty()).then(|| cause.join("; "));
    let profile = names.project().rules.profile.as_ref();
    let needs = crate::rules::requirement::tightest(
        std::iter::once(&finding)
            .chain(&also)
            .filter(|f| needs_profile(names.project(), f))
            .filter_map(|f| f.requirement.as_ref()),
    )
    .iter()
    .filter_map(|r| crate::rules::requirement::describe(r, profile))
    .collect();
    IssueRow {
        severity,
        area,
        group: IssueGroup {
            code: finding.code.to_string(),
            key: String::new(),
            title: rules::group_title(&finding.code),
        },
        detail: IssueDetail {
            cause,
            fix: crate::library::standards::Context::current()
                .ok()
                .and_then(|context| {
                    let id = format!("finding/{}", finding.code)
                        .parse::<crate::help::HelpId>()
                        .ok()?;
                    let entry = context.help().ok()?.get(&id)?;
                    match &entry.facts {
                        crate::help::Facts::Finding { fix, .. } => Some(fix.clone()),
                        _ => None,
                    }
                }),
        },
        title,
        finding,
        also,
        needs,
    }
}

/// Every raw finding of the project, by area. Grouping belongs to the
/// Issues report; production checks need each finding independently.
fn collect(
    project: &Project,
    drafts: &Drafts,
    graph: &layout::CopperGraph,
    settings: &layout::CheckSettings,
) -> Result<Vec<(IssueArea, Vec<Finding>)>> {
    let copper = layout::BoardCopper::of(project);
    let graph = layout::GraphSource::given(graph);
    let (families, _) = layout::check_families(project, &copper, &graph, settings, &mut |_| None);
    Ok(vec![
        (IssueArea::Component, component_findings(project, drafts)?),
        (IssueArea::Schematic, schematic_findings(project)),
        (
            IssueArea::Board,
            board_area(families.into_iter().flat_map(|(_, f)| f), project),
        ),
    ])
}

/// The publish findings and drawing lint of every draft.
fn component_findings(project: &Project, drafts: &Drafts) -> Result<Vec<Finding>> {
    let mut component = Vec::new();
    for report in completeness::drafts(project, drafts)? {
        component.extend(report.findings);
    }
    Ok(component)
}

/// The completeness, purchasing and electrical findings of every
/// instance, import disagreements and variant findings.
fn schematic_findings(project: &Project) -> Vec<Finding> {
    let mut schematic = Vec::new();
    for instance in &project.instances {
        match completeness::instance(project, instance.id) {
            Ok(report) => {
                schematic.extend(report.findings);
                // A part kept off the BOM (a mechanical part, docs/
                // mechanical-parts.md, or one excluded from it) or one
                // the active variant does not fit is not bought.
                let decision = completeness::assembly(project, instance);
                if !decision.purchasing || !decision.populated() {
                    continue;
                }
                if report.purchasing.state == completeness::PurchasingState::NoPart {
                    schematic.push(Finding::new(
                        crate::diagnostics::FindingCode::PurchasingNoPart,
                        format!("{} has no Part chosen.", instance.designator),
                        vec![ObjectRef::Instance { id: instance.id }],
                    ));
                }
                schematic.extend(report.purchasing.findings);
            }
            Err(error) => schematic.push(Finding::new(
                crate::diagnostics::FindingCode::InstanceCheckFailed,
                format!("{} cannot be checked: {error}", instance.designator),
                vec![ObjectRef::Instance { id: instance.id }],
            )),
        }
    }
    schematic.extend(erc::checks(project));
    schematic.extend(crate::model::import_review::findings(project));
    schematic.extend(crate::instances::variants::findings(project));
    schematic
}

/// The Board area's findings: the board check families' (`board`), then
/// the board interface's and the assembly link's.
fn board_area(board: impl IntoIterator<Item = Finding>, project: &Project) -> Vec<Finding> {
    let mut out: Vec<Finding> = board.into_iter().collect();
    out.extend(crate::interface::list::checks(project));
    out.extend(crate::interface::assembly_link::checks(project));
    out
}
