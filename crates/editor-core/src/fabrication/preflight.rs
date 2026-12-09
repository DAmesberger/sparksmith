//! The production check run before export, and the waiver commands.
//!
//! The report is the project's issues (design rules checked under the
//! chosen fabrication profile) plus production findings: unrouted nets,
//! unfilled or stale fills, parts without a footprint or placement, parts
//! shown with only an envelope model, legend over pads or off the board and
//! slots the drill file cannot route. Errors block export unless waived, and
//! those whose files would not be the design, or would short two nets, may
//! not be ([`NO_WAIVER`]); waivers are saved in the project
//! (`Project::production`).
use super::snapshot::ProductionSnapshot;
use crate::diagnostics::{Error, Measured, ObjectRef, Result, Unit};
use crate::geometry::{Bounds, Point, polyline_polygon_distance};
use crate::ids::{DefinitionId, Id};
use crate::issues::{IssueArea, IssueRow, Severity};
use crate::layout::board_edge::{BoardEdges, EdgeLoopKind, EdgeVerdict};
use crate::layout::{self, BoardDrawing, CopperRing, PlacedItem};
use crate::library::{Drafts, PackageModel};
use crate::model::board::CutoutKind;
use crate::model::production::{
    Acceptance, MAX_ACCEPTED, MAX_WAIVE_KEYS, MAX_WAIVER_TEXT, Production, Subject, Waiver,
};
use crate::model::{CopperLayer, Layer, Project, Track};
use crate::rules::RuleProfile;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Waive or restore pre-flight findings. Each is one undo step; a command
/// that changes nothing is not.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "command", content = "params", deny_unknown_fields)]
pub enum FabricationCommand {
    /// Accept pre-flight findings for fabrication, by their keys, with one
    /// optional reason, as one undo step. Replaces earlier waivers of the
    /// same keys. What each finding measures now is kept: the waiver holds
    /// while it measures the same or better. `profile` is the fab profile
    /// the findings were read under (`fabrication.preflight`'s), the
    /// board's own when left out. Refused whole, changing nothing, when any
    /// key is empty, a key or the reason is too long or not printable, or
    /// the host requires a reason and none is given.
    #[serde(rename = "fabrication.waive")]
    Waive {
        keys: Vec<String>,
        #[serde(default)]
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<ProfileChoice>,
    },
    /// Remove the waiver of a key.
    #[serde(rename = "fabrication.unwaive")]
    Unwaive { key: String },
    /// Persist a manufacturing panelization specification on the project.
    #[serde(rename = "fab.panel_set")]
    PanelSet {
        panel: crate::model::panel::PanelSpec,
    },
    /// Clear the project's persisted panelization specification.
    #[serde(rename = "fab.panel_clear")]
    PanelClear {},
}

// A new command chooses its permission class here.
declare_entries!(FabricationCommand in checks {
    Waive "fabrication.waive" Ask "Waive a production finding",
    Unwaive "fabrication.unwaive" Edit "Withdraw a waiver",
    PanelSet "fab.panel_set" Edit "Set panelization spec" [in fab, since(4, 0)],
    PanelClear "fab.panel_clear" Edit "Clear panelization spec" [in fab, since(4, 0)],
});

/// Apply one waiver command; `reason_required` refuses a waiver without a
/// reason (a host setting), and `accepted` is what a
/// [`FabricationCommand::Waive`] accepts ([`accepted`]). A refused command
/// leaves `production` unchanged.
pub fn apply(
    production: &mut Production,
    command: FabricationCommand,
    reason_required: bool,
    accepted: &BTreeMap<String, Accepted>,
) -> Result<()> {
    let waivers = &mut production.waivers;
    match command {
        FabricationCommand::Waive { keys, reason, .. } => {
            let reason = reason.trim().to_string();
            let keys: BTreeSet<String> = keys.iter().map(|k| k.trim().to_string()).collect();
            if keys.is_empty() || keys.contains("") {
                return Err(Error::Invalid(
                    "fabrication.waiver_key: a waiver needs a finding key".into(),
                ));
            }
            if let Some(k) = keys.iter().find(|k| unwaivable(k)) {
                let code = k.split_whitespace().next().unwrap_or_default();
                return Err(Error::Conflict(format!(
                    "fabrication.not_waivable: `{k}` cannot be waived; {}",
                    instead(code)
                )));
            }
            if reason_required && reason.is_empty() {
                return Err(Error::Invalid(
                    "fabrication.waiver_reason: a reason is required to waive findings (Settings)"
                        .into(),
                ));
            }
            let unstated = |k: &String| {
                needs_reason(code_of(k))
                    || accepted
                        .get(k)
                        .is_some_and(|a| a.subject.given_for.is_some())
            };
            if reason.is_empty() && keys.iter().any(unstated) {
                return Err(Error::Invalid(
                    "fabrication.waiver_reason: the fabricator states nothing about this, so \
                     accepting it needs a reason"
                        .into(),
                ));
            }
            if keys.len() > MAX_WAIVE_KEYS
                || reason.len() > MAX_WAIVER_TEXT
                || reason.chars().any(char::is_control)
                || keys
                    .iter()
                    .any(|k| k.len() > MAX_WAIVER_TEXT || k.chars().any(char::is_control))
            {
                return Err(Error::Invalid(format!(
                    "fabrication.waiver_bounds: keys and reasons are printable, at most {MAX_WAIVER_TEXT} bytes; at most {MAX_WAIVE_KEYS} keys a request"
                )));
            }
            if let Some(k) = keys
                .iter()
                .find(|k| crate::model::production::StoredKey::parse(k).is_none())
            {
                return Err(Error::Invalid(format!(
                    "fabrication.waiver_key: `{k}` is not a finding's key (its code, a space and the objects it names as JSON, as fabrication.preflight gives it)"
                )));
            }
            if let Some(k) = keys.iter().find(|k| {
                accepted.get(*k).is_some_and(|a| {
                    let vias = a.subject.given_for.as_ref().map_or(0, |g| g.vias.len());
                    a.measured.len().max(vias) > MAX_ACCEPTED
                })
            }) {
                return Err(Error::Limit(format!(
                    "fabrication.waiver_bounds: `{k}` measures more than {MAX_ACCEPTED} numbers"
                )));
            }
            for key in keys {
                let what = accepted.get(&key).cloned().unwrap_or_default();
                let waiver = Waiver {
                    accepted: what.measured,
                    footprints: what.subject.footprints,
                    given_for: what.subject.given_for,
                    reason: reason.clone(),
                    key,
                };
                match waivers.binary_search_by(|w| w.key.as_str().cmp(&waiver.key)) {
                    Ok(i) => waivers[i] = waiver,
                    Err(i) => waivers.insert(i, waiver),
                }
            }
        }
        FabricationCommand::Unwaive { key } => {
            let Ok(i) = waivers.binary_search_by(|w| w.key.as_str().cmp(key.trim())) else {
                return Err(Error::NotFound(
                    "fabrication.waiver_missing: that finding is not waived".into(),
                ));
            };
            waivers.remove(i);
        }
        FabricationCommand::PanelSet { panel } => {
            panel.validate()?;
            production.panel = Some(panel);
        }
        FabricationCommand::PanelClear {} => {
            production.panel = None;
        }
    }
    Ok(())
}

/// The profile a `fabrication.preflight` query checks under.
pub use crate::rules::ProfileChoice;

/// One pre-flight finding.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PreflightItem {
    /// Stable identity for waivers: the finding code and the objects it
    /// names, encoded by [`key`].
    pub key: String,
    pub code: String,
    pub severity: Severity,
    /// One line naming objects by their user names.
    pub title: String,
    /// What resolves it, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    pub objects: Vec<ObjectRef>,
    /// The saved waiver, when the user accepted this finding and it still
    /// measures what was accepted, or better.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiver: Option<Waiver>,
    /// The saved waiver that no longer accepts this finding, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lapsed: Option<Lapsed>,
    /// What the check measured against its limits; none for a finding that
    /// is a fact without a number, whose waiver goes by its key alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub measured: Vec<Measured>,
    /// What the board needs of the fab profile for this finding to clear,
    /// when the limit it breaks is the profile's own rule: the measured
    /// value, the profile's limit and its source. Such a finding is
    /// resolved by a profile that allows it (`fabrication.profile_suggestions`)
    /// or by changing the design, never by a waiver
    /// ([`Self::offers_waiver`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<crate::rules::requirement::Needed>,
    /// What the fab profile does not state, where the fabricator's own
    /// sources disagree; `source` quotes them. Such a finding is waived only
    /// with a reason, for this profile and these vias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_stated: Option<crate::rules::requirement::Needed>,
}

/// A waiver that counts for nothing: what it accepted, and why it no longer
/// holds ("Was accepted at 0.15 mm, is now 0.12 mm").
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Lapsed {
    pub waiver: Waiver,
    pub text: String,
}

impl PreflightItem {
    /// An error nobody waived: it blocks export.
    pub fn blocks(&self) -> bool {
        self.severity == Severity::Error && self.waiver.is_none()
    }

    /// Whether a host offers to waive this finding: not one that may not
    /// be waived ([`can_waive`]), and not one the board's geometry asks
    /// more of the fab profile for ([`Self::needs`]): a part drawn to its
    /// datasheet is made by a profile that allows it, not waived.
    pub fn offers_waiver(&self) -> bool {
        self.needs.is_none() && can_waive(&self.code)
    }
}

/// `fabrication.preflight`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PreflightReport {
    /// The fab profile the design was checked under.
    pub profile: String,
    /// Most severe first.
    pub items: Vec<PreflightItem>,
    pub errors: usize,
    pub warnings: usize,
    /// Waived findings (of any severity).
    pub waived: usize,
    /// Unwaived errors; export is refused while this is not 0.
    pub blocking: usize,
}

impl PreflightReport {
    pub fn ready(&self) -> bool {
        self.blocking == 0
    }
}

/// Finding codes that may not be waived, and whether one may: they live
/// with the findings ([`crate::issues`]), which hide waived findings.
pub use crate::issues::{NO_WAIVER, SLOT_UNROUTABLE, can_waive};

/// Whether the finding a waiver key names may not be waived.
fn unwaivable(key: &str) -> bool {
    !can_waive(code_of(key))
}

/// The code a waiver key begins with.
fn code_of(key: &str) -> &str {
    key.split_whitespace().next().unwrap_or_default()
}

/// Whether a waiver of `code` always states its reason.
pub fn needs_reason(code: &str) -> bool {
    crate::issues::NEEDS_REASON.contains(&code)
}

/// What a waiver accepts of one key.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Accepted {
    pub measured: Vec<Measured>,
    pub subject: Subject,
}

/// What waiving `keys` accepts on `project` (a snapshot's): the numbers of
/// every finding that shares a key, but for those another accepts too, and
/// the footprints of the pads it names. Refuses a key that names a finding
/// `project` needs more of its fab profile for (`fabrication.not_waivable`,
/// naming the need): a profile that allows it, or a change to the design,
/// resolves it. The engine runs this before [`apply`] of a waiver.
pub fn accepted(
    project: &Project,
    drafts: &Drafts,
    settings: &crate::layout::CheckSettings,
    keys: &[String],
) -> Result<BTreeMap<String, Accepted>> {
    let keys: BTreeSet<&str> = keys.iter().map(|k| k.trim()).collect();
    let mut out: BTreeMap<String, Accepted> = keys
        .iter()
        .filter_map(|k| {
            let stored = crate::model::production::StoredKey::parse(k)?;
            let accepted = Accepted {
                subject: crate::issues::waived_subject(
                    project,
                    &stored.code,
                    &stored.objects,
                    None,
                ),
                ..Accepted::default()
            };
            Some(((*k).to_owned(), accepted))
        })
        .collect();
    let take = |out: &mut BTreeMap<String, Accepted>, k: String, measured: &[Measured]| {
        let all = &mut out.entry(k).or_default().measured;
        for m in measured {
            if !all.iter().any(|a| a.accepts(m)) {
                all.retain(|a| !m.accepts(a));
                all.push(Measured {
                    within: 0.0,
                    ..m.clone()
                });
            }
        }
    };
    for row in crate::issues::production_rows(project, drafts, settings)? {
        let k = key(&row.finding.code, &row.finding.objects);
        if !keys.contains(k.as_str()) {
            continue;
        }
        if let Some(requirement) = &row.finding.requirement
            && crate::issues::needs_profile(project, &row.finding)
        {
            let need =
                crate::rules::requirement::describe(requirement, project.rules.profile.as_ref())
                    .map_or_else(String::new, |n| format!("{}; ", n.text));
            return Err(Error::Conflict(format!(
                "fabrication.not_waivable: `{k}` cannot be waived. {need}switch to a fab profile that allows it (fabrication.profile_suggestions) or change the design"
            )));
        }
        if row.finding.requirement.is_some()
            && let Some(a) = out.get_mut(&k)
        {
            a.subject = crate::issues::waived_subject(
                project,
                &row.finding.code,
                &row.finding.objects,
                row.finding.requirement.as_ref(),
            );
        }
        take(&mut out, k, &row.finding.measured);
    }
    for (k, measured) in legend_measured(project) {
        if keys.contains(k.as_str()) {
            take(&mut out, k, &measured);
        }
    }
    Ok(out)
}

/// The production findings that measure something, by key.
pub(super) fn legend_measured(project: &Project) -> Vec<(String, Vec<Measured>)> {
    let mut items = Vec::new();
    legend_against_the_board(project, &mut items);
    items.into_iter().map(|i| (i.key, i.measured)).collect()
}

/// What resolves a finding of `code` instead of a waiver, for the refusal.
fn instead(code: &str) -> &'static str {
    match code {
        "board.check_limit" => "the board checks must finish before fabrication",
        "board.unrouted" => "route the connection",
        "board.unplaced" => {
            "place the part (Update PCB); to leave it unassembled, mark it Not fitted in a variant"
        }
        "rules.no_fab_profile" => "choose a fab profile",
        crate::layout::fill::CLEARANCE_UNLISTED | "fill.stale" | "fabrication.fill_unfilled" => {
            "refill the fill"
        }
        "fill.overlap" => "refill the fill, or move the copper apart",
        "board.overlap" => "move the copper apart",
        "board.shape_unsolved" | layout::outline::SHAPE_OPEN | layout::outline::SHAPE_INVALID => {
            "make the board outline valid (Board shape)"
        }
        layout::via_fill::NOT_MADE => {
            "choose a fab profile that makes it (fabrication.profile_suggestions), or change the via"
        }
        "fabrication.no_footprint" => {
            "choose a footprint for the part, or take it out of the design"
        }
        "instance.check_failed" => "restore what the part refers to",
        c if c.starts_with(SLOT_UNROUTABLE) => {
            "draw the plated slot as a straight slot with round ends, or make it unplated"
        }
        _ => "re-pick or acknowledge the reference",
    }
}

/// The waiver key of a finding: its code and the objects it names.
pub fn key(code: &str, objects: &[ObjectRef]) -> String {
    crate::model::production::waiver_key(code, objects)
}

/// Pre-flight severity of an issue row: unrouted connections, unplaced
/// parts, stale fills and an unsolved outline block production;
/// component-area findings (drafts and library definitions) and to-dos
/// (such as parts without a purchasable Part) are warnings; information
/// is left out.
fn severity(row: &IssueRow) -> Option<Severity> {
    let code = row.finding.code.as_str();
    if matches!(
        code,
        "board.unrouted"
            | "board.unplaced"
            | "fill.stale"
            | "board.shape_unsolved"
            | layout::outline::SHAPE_OPEN
            | layout::outline::SHAPE_INVALID
            | layout::dimensions::REFERENCE_LOST
            | layout::dimensions::REFERENCE_INEXACT
            | crate::interface::findings::ASSEMBLY_CYCLE
    ) {
        return Some(Severity::Error);
    }
    match (row.area, row.severity) {
        (_, Severity::Info) => None,
        (IssueArea::Component, Severity::Error) | (_, Severity::ToDo) => Some(Severity::Warning),
        (_, s) => Some(s),
    }
}

/// The pre-flight report of `project` checked under `profile` (the
/// project's own rules when `None`; overrides and net classes are kept):
/// [`check`] of the [`ProductionSnapshot`] they resolve to; a profile the
/// design cannot take is refused (`fabrication.profile_refused`), with no
/// report and nothing to waive. An export resolves the snapshot once and
/// checks and writes from it.
pub fn report(
    project: &Project,
    drafts: &Drafts,
    profile: Option<&RuleProfile>,
    settings: &crate::layout::CheckSettings,
) -> Result<PreflightReport> {
    check(
        &ProductionSnapshot::resolve(project, profile)?,
        drafts,
        settings,
    )
}

/// The pre-flight report of `snapshot`. Fill copper computed under other
/// rules is reported stale: refill under the fabrication profile before
/// export. `settings` are the host's check settings
/// ([`crate::Engine::check_settings`]).
pub fn check(
    snapshot: &ProductionSnapshot<'_>,
    drafts: &Drafts,
    settings: &crate::layout::CheckSettings,
) -> Result<PreflightReport> {
    let mut items = Vec::new();
    let p: &Project = snapshot.project();
    for row in &crate::issues::production_rows(p, drafts, settings)? {
        let Some(severity) = severity(row) else {
            continue;
        };
        let mut found = item(
            &row.finding.code,
            severity,
            row.title.clone(),
            row.detail.fix.clone(),
            row.finding.objects.clone(),
        );
        found.not_stated = crate::issues::not_stated(p, &row.finding);
        if found.not_stated.is_none() {
            found.needs = row
                .finding
                .requirement
                .as_ref()
                .and_then(|r| crate::rules::requirement::describe(r, p.rules.profile.as_ref()));
        }
        found.measured.clone_from(&row.finding.measured);
        items.push(found);
    }
    production_findings(p, drafts, &mut items);
    if p.rules.profile.is_none() {
        items.push(item(
            "rules.no_fab_profile",
            Severity::Error,
            "The board has no fab profile, so no manufacturing rule was checked".into(),
            Some("Choose the fabricator's fab profile (Board › Rules)".into()),
            Vec::new(),
        ));
    }
    for i in &mut items {
        // A saved waiver of a finding with needs is ignored, like one of an
        // unwaivable code: a profile that allows it or a design change clears it.
        if unwaivable(&i.key) || i.needs.is_some() {
            continue;
        }
        let subject = || {
            let requirement = i.not_stated.as_ref().map(|n| &n.requirement);
            crate::issues::waived_subject(p, &i.code, &i.objects, requirement)
        };
        match p.production.acceptance(&i.key, &i.measured, subject) {
            Acceptance::None => {}
            Acceptance::Holds(waiver) => i.waiver = Some(waiver.clone()),
            Acceptance::Lapsed(waiver, text) => {
                i.lapsed = Some(Lapsed {
                    waiver: waiver.clone(),
                    text,
                });
            }
        }
    }
    // Of findings that share a key, one nobody accepts stands for them.
    items.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.code.cmp(&b.code))
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| a.waiver.is_some().cmp(&b.waiver.is_some()))
    });
    items.dedup_by(|a, b| a.key == b.key);
    let count = |s: Severity| items.iter().filter(|i| i.severity == s).count();
    Ok(PreflightReport {
        profile: p.rules.profile_name(),
        errors: count(Severity::Error),
        warnings: count(Severity::Warning),
        waived: items.iter().filter(|i| i.waiver.is_some()).count(),
        blocking: items.iter().filter(|i| i.blocks()).count(),
        items,
    })
}

fn item(
    code: &str,
    severity: Severity,
    title: String,
    fix: Option<String>,
    objects: Vec<ObjectRef>,
) -> PreflightItem {
    PreflightItem {
        key: key(code, &objects),
        code: code.into(),
        severity,
        title,
        fix,
        objects,
        waiver: None,
        lapsed: None,
        measured: Vec::new(),
        needs: None,
        not_stated: None,
    }
}

/// Findings only production needs: parts without a footprint or with an
/// empty value field (the BOM's Value would be blank), fills never
/// computed, parts with only an envelope 3D model, unpublished draft
/// changes of definitions in use, plated slots the drill file cannot route,
/// legend ink over pad openings and legend ink off the board.
fn production_findings(project: &Project, drafts: &Drafts, items: &mut Vec<PreflightItem>) {
    if let Some(panel_spec) = &project.production.panel {
        match super::panel::check(project, panel_spec) {
            Ok(report) => {
                for f in report.findings {
                    items.push(item(
                        f.code,
                        Severity::Error,
                        f.message,
                        Some("Adjust the panel spec or run fab.panel_suggest".into()),
                        Vec::new(),
                    ));
                }
            }
            Err(e) => {
                items.push(item(
                    "panel.invalid",
                    Severity::Error,
                    e.to_string(),
                    Some(
                        "Fix or clear the panel spec with fab.panel_set or fab.panel_clear".into(),
                    ),
                    Vec::new(),
                ));
            }
        }
    }
    // Drafts whose content differs from the revision they edit (an open
    // draft identical to its base is no pending change).
    let drafted: BTreeSet<DefinitionId> = drafts
        .items
        .iter()
        .filter(|d| {
            let base = d.base.and_then(|revision| {
                project.library.definition(crate::ids::DefinitionRef {
                    kind: d.definition.kind(),
                    id: d.id,
                    revision,
                })
            });
            base.is_none_or(|(meta, definition)| meta != d.meta || definition != d.definition)
        })
        .map(|d| d.id)
        .collect();
    for instance in &project.instances {
        let objects = vec![ObjectRef::Instance { id: instance.id }];
        let unvalued =
            crate::instances::effective_fields(&project.library, instance).is_ok_and(|fields| {
                fields.iter().any(|f| {
                    f.value.is_none()
                        && crate::library::standard_fields::is_value_field(
                            &project.library,
                            f.field,
                        )
                })
            });
        if unvalued {
            items.push(item(
                "fabrication.no_value",
                Severity::Warning,
                format!("{} has no Value", instance.designator),
                Some("Fill in the part's value field".into()),
                objects.clone(),
            ));
        }
        let resolved = crate::instances::resolve(&project.library, instance).ok();
        match resolved.as_ref().and_then(|r| r.physical) {
            None => items.push(item(
                "fabrication.no_footprint",
                Severity::Error,
                format!("{} has no footprint", instance.designator),
                Some("Choose a footprint for the part, or remove the part".into()),
                objects,
            )),
            Some(physical) => {
                if matches!(
                    physical.package.definition.model,
                    PackageModel::Envelope { .. }
                ) {
                    items.push(item(
                        "fabrication.envelope_model",
                        Severity::Warning,
                        format!("{} has only an envelope 3D model", instance.designator),
                        Some("Generate or import a 3D model for the package".into()),
                        objects.clone(),
                    ));
                }
                let lineages = [
                    instance.component.id,
                    physical.footprint.id,
                    physical.binding.id,
                    physical.package.id,
                ];
                if lineages.iter().any(|l| drafted.contains(l)) {
                    items.push(item(
                        "fabrication.draft_pending",
                        Severity::Warning,
                        format!(
                            "{} uses a definition with unpublished draft changes",
                            instance.designator
                        ),
                        Some("Review and publish the draft, or discard it".into()),
                        objects,
                    ));
                }
            }
        }
    }
    for fill in &project.fills {
        if fill.computed.is_none() {
            items.push(item(
                "fabrication.fill_unfilled",
                Severity::Error,
                format!("Fill {} has never been filled", fill.name),
                Some("Refill the fills".into()),
                vec![ObjectRef::Fill { id: fill.id }],
            ));
        }
    }
    for cutout in &project.board().cutouts {
        if cutout.kind == (CutoutKind::Slot { plated: true })
            && super::drill::stadium(&cutout.outline).is_none()
        {
            items.push(item(
                &format!("{SLOT_UNROUTABLE}.{}", cutout.id.map_or(0, |id| id.0)),
                Severity::Error,
                "A plated board slot is not a straight slot the drill file can route".into(),
                Some("Draw the plated slot as a straight slot with round ends".into()),
                Vec::new(),
            ));
        }
    }
    silk_over_pads(project, items);
    legend_against_the_board(project, items);
}

/// How far a legend item is from staying on the board. Worse is greater.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LegendFault {
    /// Closer than the silkscreen edge clearance.
    Close { gap: f64, near: EdgeLoopKind },
    /// Over a cutout or slot.
    Inside(CutoutKind),
    /// Past the outer outline.
    Outside,
}

impl LegendFault {
    fn rank(self) -> u8 {
        match self {
            Self::Close { .. } => 0,
            Self::Inside(_) => 1,
            Self::Outside => 2,
        }
    }
}

/// The name a legend finding gives a part's legend text: at most
/// `board_text::MAX_NAME_CHARS` characters of its own text.
fn legend_name(text: &str, designator: &str) -> String {
    if text == designator {
        return format!("Designator {designator}");
    }
    format!(
        "Legend text {} of {designator}",
        crate::model::board_text::first_line(text)
    )
}

/// Legend text past the board's outline or over a cutout or slot: the
/// fabricator trims it, so the text can't be read. With a silkscreen edge
/// clearance in the rules, text closer than that to an edge is reported too.
/// One finding per text on the printed sides. Legend lines may run past an
/// edge: a part that overhangs the board, such as a module's antenna end,
/// draws its outline there, and a trimmed line loses nothing.
fn legend_against_the_board(project: &Project, items: &mut Vec<PreflightItem>) {
    let limit = project.rules.effective().silkscreen.edge_clearance;
    let edges = BoardEdges::of(project);
    let names: BTreeMap<Id, (&str, DefinitionId)> = project
        .instances
        .iter()
        .filter_map(|instance| {
            let footprint = crate::instances::resolve(&project.library, instance)
                .ok()?
                .physical?
                .footprint
                .id;
            Some((instance.id, (instance.designator.as_str(), footprint)))
        })
        .collect();
    for graphic in layout::placed_graphics(project) {
        let BoardDrawing::Silkscreen(side) = graphic.layer else {
            continue;
        };
        let printed = match side {
            Layer::Top => project.stackup.silkscreen_top,
            Layer::Bottom => project.stackup.silkscreen_bottom,
        };
        if !printed {
            continue;
        }
        let PlacedItem::Text(text) = &graphic.item else {
            continue;
        };
        let strokes = layout::legend::text_strokes(text, &project.rules.effective().silkscreen);
        let mut worst: Option<LegendFault> = None;
        for points in &strokes.strokes {
            let single = points.first().map(|p| [*p, *p]);
            let pairs = points
                .windows(2)
                .map(|w| [w[0], w[1]])
                .chain(single.filter(|_| points.len() == 1));
            for [start, end] in pairs {
                let ink = CopperRing::of_track(&Track {
                    id: Id::default(),
                    net: Id::default(),
                    start,
                    end,
                    width: strokes.width,
                    layer: CopperLayer::from(side),
                    locked: false,
                });
                let fault = match edges.verdict(&ink, limit) {
                    EdgeVerdict::Clear => continue,
                    EdgeVerdict::Outside => LegendFault::Outside,
                    EdgeVerdict::Inside(kind) => LegendFault::Inside(kind),
                    EdgeVerdict::TooClose { gap, near } => LegendFault::Close { gap, near },
                };
                let worse = match (worst, fault) {
                    (None, _) => true,
                    (
                        Some(LegendFault::Close { gap: a, .. }),
                        LegendFault::Close { gap: b, .. },
                    ) => b < a,
                    (Some(w), f) => f.rank() > w.rank(),
                };
                if worse {
                    worst = Some(fault);
                }
            }
        }
        let Some(fault) = worst else {
            continue;
        };
        let (name, hint, objects) = match graphic.owner {
            layout::GraphicOwner::BoardText { id } => (
                format!(
                    "Board text {}",
                    crate::model::board_text::first_line(&text.text)
                ),
                "Move the text",
                vec![ObjectRef::BoardText { id }],
            ),
            layout::GraphicOwner::Part { instance, graphic } => {
                // placed_graphics includes only instances with resolved footprints.
                let Some(&(designator, footprint)) = names.get(&instance) else {
                    continue;
                };
                (
                    legend_name(&text.text, designator),
                    "Move the text on the part's Placement card, or move the part",
                    vec![
                        ObjectRef::Instance { id: instance },
                        ObjectRef::LibraryObject {
                            definition: footprint,
                            local: graphic.0,
                        },
                    ],
                )
            }
        };
        let (code, title) = match fault {
            LegendFault::Outside => (
                "fabrication.legend_outside",
                format!("{name} runs outside the board"),
            ),
            LegendFault::Inside(kind) => (
                "fabrication.legend_outside",
                format!("{name} runs into {}", EdgeLoopKind::Cutout(kind).describe()),
            ),
            LegendFault::Close { gap, near } => (
                "fabrication.legend_edge",
                format!(
                    "{name} is {gap:.2} mm from {}; needs {limit} mm",
                    near.describe()
                ),
            ),
        };
        let mut finding = item(code, Severity::Warning, title, Some(hint.into()), objects);
        if let LegendFault::Close { gap, .. } = fault {
            finding.measured = vec![Measured::at_least(gap, limit, Unit::Mm, 1e-8)];
        }
        items.push(finding);
    }
}

/// Legend strokes that reach into a solder-mask opening of a pad on the
/// same side: the fabricator clips that ink.
fn silk_over_pads(project: &Project, items: &mut Vec<PreflightItem>) {
    let rules = project.rules.effective();
    let tol = 0.01;
    let mut openings: Vec<(Layer, Vec<Point>, Bounds)> = Vec::new();
    for pad in layout::placed_pads(project) {
        let Some(by) = pad.mask_expansion(rules.mask.expansion) else {
            continue;
        };
        // A hole in an opening (mask the growth left) is not looked for:
        // ink there is reported too.
        for piece in pad.pad.shape.offset_pieces(by, tol) {
            let ring = piece.outer.transformed(&pad.pad_transform()).flatten(tol);
            let Some(bounds) = Bounds::of(ring.iter().copied()) else {
                continue;
            };
            if pad.pad.kind.through_hole() {
                openings.push((Layer::Top, ring.clone(), bounds));
                openings.push((Layer::Bottom, ring, bounds));
            } else {
                openings.push((pad.layer, ring, bounds));
            }
        }
    }
    let graphics = layout::placed_graphics(project);
    // Openings near each stroke from a bounds grid, not every opening;
    // at most the copper checks' pair budget for this many shapes
    // (`layout::check_pair_budget`), which only ink piled on pads reaches.
    let grid = layout::grid::BoundsGrid::new(openings.iter().map(|o| Some(o.2)), 0.0);
    let budget = layout::check_pair_budget(openings.len().saturating_add(graphics.len()));
    let mut near = Vec::new();
    let mut flagged: BTreeSet<(layout::Whose, Layer)> = BTreeSet::new();
    let mut pairs = 0usize;
    for graphic in graphics {
        let BoardDrawing::Silkscreen(side) = graphic.layer else {
            continue;
        };
        let printed = match side {
            Layer::Top => project.stackup.silkscreen_top,
            Layer::Bottom => project.stackup.silkscreen_bottom,
        };
        if !printed {
            continue;
        }
        let whose = graphic.whose();
        if flagged.contains(&(whose, side)) {
            continue;
        }
        let strokes: Vec<(Vec<Point>, f64, bool, bool)> = match &graphic.item {
            PlacedItem::Shape {
                shape,
                width,
                filled,
            } => {
                let closed = matches!(
                    shape,
                    crate::geometry::Shape::Rect { .. }
                        | crate::geometry::Shape::Circle { .. }
                        | crate::geometry::Shape::Polygon { .. }
                );
                vec![(shape.flatten(tol), *width, closed, *filled)]
            }
            PlacedItem::Text(text) => {
                let s = layout::legend::text_strokes(text, &rules.silkscreen);
                s.strokes
                    .into_iter()
                    .map(|p| (p, s.width, false, false))
                    .collect()
            }
        };
        'strokes: for (points, width, closed, filled) in strokes {
            let Some(bounds) = Bounds::of(points.iter().copied()) else {
                continue;
            };
            let reach = width / 2.0;
            let bounds = bounds.inflated(reach);
            grid.near(&bounds, 0.0, &mut near);
            for (s, ring, b) in near.iter().filter_map(|k| openings.get(*k)) {
                if *s != side || !b.intersects(&bounds) {
                    continue;
                }
                pairs += 1;
                if pairs > budget {
                    items.push(item(
                        "fabrication.silk_check_limit",
                        Severity::Warning,
                        "The legend-over-pad check stopped at its limit".into(),
                        None,
                        Vec::new(),
                    ));
                    return;
                }
                let mut path: Vec<Point> = if points.len() == 1 {
                    vec![points[0], points[0]]
                } else {
                    points.clone()
                };
                if closed && points.len() >= 3 {
                    path.push(points[0]);
                }
                let inside_filled = filled
                    && points.len() >= 3
                    && ring
                        .iter()
                        .any(|q| crate::geometry::polygon_contains(&points, *q));
                let threshold = if filled {
                    reach.max(1e-9)
                } else {
                    reach - 1e-9
                };
                let hits = inside_filled || polyline_polygon_distance(&path, ring) < threshold;
                if hits {
                    flagged.insert((whose, side));
                    break 'strokes;
                }
            }
        }
    }
    let names: BTreeMap<Id, &str> = project
        .instances
        .iter()
        .map(|i| (i.id, i.designator.as_str()))
        .collect();
    for (whose, side) in flagged {
        let (name, object) = match whose {
            layout::Whose::Part(id) => (
                names.get(&id).copied().unwrap_or("a part").to_owned(),
                ObjectRef::Instance { id },
            ),
            layout::Whose::BoardText(id) => (
                format!(
                    "board text {}",
                    project.board_text(id).map_or_else(String::new, |t| {
                        crate::model::board_text::first_line(&t.text)
                    })
                ),
                ObjectRef::BoardText { id },
            ),
        };
        items.push(item(
            "fabrication.silk_over_pad",
            Severity::Warning,
            format!(
                "Legend of {name} runs into a pad opening on the {} side",
                match side {
                    Layer::Top => "top",
                    Layer::Bottom => "bottom",
                }
            ),
            Some("Move the legend clear of the pads; the fabricator clips ink in openings".into()),
            vec![object],
        ));
    }
}

#[cfg(test)]
mod h19_tests {
    use super::*;
    use crate::library::graphics::{DrawingLayer, Fill, FootprintGraphic, Item, ShapeNm, Side};
    use crate::units::{Nm, PointNm};

    #[test]
    fn silk_over_pads_checks_filled_shapes_closing_edge_and_stackup_flags() -> Result<()> {
        let engine = crate::Engine::demo()?;
        let base = engine.project().clone();
        // Find a top-side placed footprint and one of its pads in local coordinates.
        let placement = base
            .placements
            .iter()
            .find(|p| p.layer == Layer::Top)
            .ok_or_else(|| Error::NotFound("top placement".into()))?;
        let inst = base
            .instance(placement.instance)
            .ok_or_else(|| Error::NotFound("instance".into()))?;
        let resolved = crate::instances::resolve(&base.library, inst)?;
        let fp_ref = resolved
            .physical
            .ok_or_else(|| Error::NotFound("physical".into()))?
            .footprint;
        let pad_pos = fp_ref
            .definition
            .pads
            .first()
            .ok_or_else(|| Error::NotFound("pad".into()))?
            .position
            .to_mm_f64();

        // 1. Filled silkscreen rectangle (width 0.0) covering the pad must be flagged.
        let mut filled_proj = base.clone();
        let fp = filled_proj
            .library
            .footprints
            .iter_mut()
            .find(|f| f.id == fp_ref.id && f.revision == fp_ref.revision)
            .ok_or_else(|| Error::NotFound("footprint".into()))?;
        fp.definition.graphics.clear();
        fp.definition.graphics.push(FootprintGraphic {
            id: crate::ids::GraphicId(9001),
            layer: DrawingLayer::Silkscreen,
            side: Side::Component,
            item: Item::Shape {
                shape: ShapeNm::rect(
                    PointNm::from_mm_f64_rounded([pad_pos[0] - 0.1, pad_pos[1] - 0.1])?,
                    PointNm::from_mm_f64_rounded([pad_pos[0] + 0.1, pad_pos[1] + 0.1])?,
                ),
                width_nm: Nm::ZERO,
                fill: Fill::Solid,
            },
        });
        let mut items = Vec::new();
        silk_over_pads(&filled_proj, &mut items);
        assert!(
            items.iter().any(|i| i.code == "fabrication.silk_over_pad"),
            "filled width-0 silkscreen over pad must be reported"
        );

        // 2. Disabling top silkscreen in stackup must suppress top-side findings.
        filled_proj.stackup.silkscreen_top = false;
        let mut no_silk_items = Vec::new();
        silk_over_pads(&filled_proj, &mut no_silk_items);
        assert!(
            no_silk_items
                .iter()
                .all(|i| i.code != "fabrication.silk_over_pad"),
            "disabled top silkscreen must not flag top-side silk_over_pad"
        );
        Ok(())
    }
}
