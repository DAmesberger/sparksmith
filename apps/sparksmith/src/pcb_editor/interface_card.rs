//! The board interface in the desktop (docs/architecture/board-interface.md;
//! slice B6): the Board card's Interface section, the Placement card's
//! Interface section, the two docked previews and the datums drawn in
//! Layout and 3D.
//!
//! **Interface section.** Its status in one chip ("Not published",
//! "Published · revision 3", "3 datums changed since revision 14",
//! "Broken reference"), the assembly link with Link… or Update…, the
//! published design with Publish…, then the datums as a `kit::list`
//! (direction A): exported datums grouped as Board, Holes and Parts, each
//! with its kind and slot, then what may be exported but is not (board
//! parameters, part datums the package does not mark for the linked design)
//! under "Not exported". A row's action marks it for export
//! (`interface.export`) or unmarks it (`interface.unexport`; ⌫ too); an
//! automatic datum is withdrawn by switching its rule off in "Automatic"
//! (`interface.auto`). Hovering or selecting a row lights its datum on the
//! canvas and in 3D.
//!
//! **Previews.** Publish… docks the publish preview as an impact review:
//! what changed since the last publish, datum by datum, and the linked
//! linked design's dry run, the features that would fail first; then the tier
//! and the file. Update… docks the linked design preview: the references,
//! board edges, holes and parts that would move. Both run off the UI
//! thread through the automation session's own requests
//! ([`super::interface_host`]); Apply sends the one typed command the
//! request records, one undo step. A preview older than the document reads
//! "The project changed · Recompute".
//!
//! Every list is bounded; every message names objects, never ids or codes.
use super::PcbEditor;
use super::datum_paint::{self, Look};
use super::interface_host::{self, AutoReloadOutcome, Done, Job, Running};
use crate::kit::{
    self,
    card::CardResponse,
    dialog::{DialogAction, DialogPanel},
    list::{self, Action, Columns, Effect, Layout, Line, ListState, ListView, Row, RowKey},
    review::{ReviewAction, ReviewGroup, ReviewLine, ReviewPanel},
    severity::Level,
    toast,
};
use egui::Ui;
use sparksmith_core::interface::assembly_link::{
    self as assembly_link, AssemblyPreview, AssemblyStatus, Conflict, FileCheck, LinkState,
    PreviewParams, Resolution, Side, UpdateParams,
};
use sparksmith_core::interface::{
    DatumRow, DatumStatus, EffectKind, ExportTarget, InterfaceCommand, InterfaceList,
    PublishParams, PublishPreview, PublishPreviewParams, list as datums,
};
use sparksmith_core::library::datum::{DatumKind, DatumName};
use sparksmith_core::model::assembly_link::{AssemblyLinkId, MAX_ASSEMBLY_LINKS};
use sparksmith_core::model::interface::{
    AutoRule, DatumId, DatumOwner, DatumRole, DatumSource, InterfaceDatum, Tier,
};
use sparksmith_core::{Engine, Id, Operation, Project};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// Something that may be exported and is not: a row under "Not exported".
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Candidate {
    pub target: ExportTarget,
    pub name: String,
    pub kind: DatumKind,
}

/// The interface as the card shows it, for one document revision.
#[derive(Clone, Debug)]
pub(super) struct Shown {
    revision: u64,
    pub list: InterfaceList,
    /// The live datums' stored identity, in the list's (slot) order.
    pub keys: Vec<InterfaceDatum>,
    pub candidates: Vec<Candidate>,
    pub assembly_link: AssemblyStatus,
}

/// The card's status chip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum State {
    Unpublished,
    Published { revision: u32 },
    Stale { revision: u32, changed: usize },
    Broken,
}

impl State {
    /// What the interface's state is: broken while a reference the
    /// linked design or the interface uses no longer resolves, stale while
    /// datums changed since the last publish.
    pub(super) fn of(list: &InterfaceList, assembly_link: &AssemblyStatus) -> Self {
        let lost = list.datums.iter().any(|d| d.status == DatumStatus::Lost);
        if assembly_link.state == LinkState::BrokenReference || (lost && list.published.is_some()) {
            return Self::Broken;
        }
        match list.published {
            None => Self::Unpublished,
            Some(revision) if list.changed > 0 => Self::Stale {
                revision,
                changed: list.changed,
            },
            Some(revision) => Self::Published { revision },
        }
    }

    pub(super) fn words(&self) -> String {
        match self {
            Self::Unpublished => "Not published".into(),
            Self::Published { revision } => format!("Published · revision {revision}"),
            Self::Stale { revision, changed } => format!(
                "{changed} datum{} changed since revision {revision}",
                if *changed == 1 { "" } else { "s" }
            ),
            Self::Broken => "Broken reference · publishing is blocked".into(),
        }
    }

    pub(super) fn level(&self) -> Option<Level> {
        match self {
            Self::Unpublished => None,
            Self::Published { .. } => Some(Level::Ok),
            Self::Stale { .. } => Some(Level::Warning),
            Self::Broken => Some(Level::Error),
        }
    }
}

/// Which file a picker is choosing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Design,
    LinkedDesign,
}

/// A docked preview and what it is waiting for.
pub(super) struct Review {
    pub(super) kind: ReviewKind,
    running: Option<Running>,
    acked: Vec<bool>,
    /// The last request's refusal, in shown words.
    refusal: Option<String>,
    /// The last publish was refused because a file is write-protected, and
    /// whether the next one replaces it.
    replace_protected: Option<bool>,
    /// The body starts at the top on its first frame.
    opening: bool,
}

pub(super) enum ReviewKind {
    Publish {
        tier: Tier,
        preview: Option<PublishPreview>,
        /// Apply was pressed: the design is being built and written.
        publishing: bool,
    },
    Assembly {
        link: AssemblyLinkId,
        preview: Option<AssemblyPreview>,
        /// Which side wins, per item both changed (`preview.conflicts`);
        /// `None` until the user chooses.
        choices: Vec<Option<Side>>,
        updating: bool,
        /// Re-route affected nets and refill stale copper fills once the update lands.
        reroute_after: bool,
        /// Watched file stamp being reviewed; acknowledged only once the user
        /// applies or dismisses this review.
        reviewed_stamp: Option<sparksmith_io::assembly_link::FileStamp>,
    },
}

type ReroutePlanResult = Result<
    (
        Vec<Operation>,
        Option<sparksmith_core::layout::autoroute::AutorouteReport>,
    ),
    String,
>;

/// Lifecycle of a deferred linked-design reroute queued by "Update & Reroute".
enum PendingReroutePhase {
    /// Waiting for the emitted `assembly.record_update` operation to land at
    /// `expected_revision` with the confirmed linked-design hash.
    WaitingForUpdate { wait_frames: u8 },
    /// Planning the reroute operations off the UI thread against
    /// `expected_revision`.
    Planning(std::sync::mpsc::Receiver<ReroutePlanResult>),
}

/// Deferred reroute / refill queued by "Update & Reroute" until the preceding
/// `assembly.record_update` operation has landed at its exact revision and
/// planning finishes off the UI thread.
struct PendingReroute {
    link_id: AssemblyLinkId,
    expected_link_hash: Option<sparksmith_core::ContentHash>,
    base_revision: u64,
    expected_revision: u64,
    affected_nets: Vec<Id>,
    refill_stale: bool,
    phase: PendingReroutePhase,
}

/// One atomic reroute batch ready to commit in a single hosted undo step at
/// `expected_revision`, together with the engine report for accurate feedback.
pub(crate) struct PendingRerouteBatch {
    pub(crate) expected_revision: u64,
    pub(crate) ops: Vec<Operation>,
    pub(crate) report: Option<sparksmith_core::layout::autoroute::AutorouteReport>,
    pub(crate) refill_only: bool,
}

/// Plan the operations needed to unroute/re-route `affected_nets` and refill
/// any stale copper fills on `project`. Shared by both the resize banner and
/// the linked-design "Update & Reroute" action (`F5`).
pub(crate) fn plan_reroute_operations(
    project: &Project,
    affected_nets: &[Id],
    refill_stale_fills: bool,
) -> Result<
    (
        Vec<Operation>,
        Option<sparksmith_core::layout::autoroute::AutorouteReport>,
    ),
    String,
> {
    use sparksmith_core::layout;
    use sparksmith_core::layout::fill::{FillCommand, RefillTarget};

    let nets: Vec<Id> = affected_nets
        .iter()
        .copied()
        .filter(|id| project.net(*id).is_some())
        .collect();
    let has_fills = !project.fills.is_empty();
    let mut ops: Vec<Operation> = Vec::new();
    let mut report = None;
    if !nets.is_empty() {
        project.rules.require().map_err(|e| e.to_string())?;
        let profile = sparksmith_io::shipped::load_routing_profile("default").unwrap_or_default();
        let brief = layout::autoroute::AutorouteBrief {
            nets,
            rip_up_existing: true,
            ..Default::default()
        };
        let strategy = sparksmith_io::shipped::load_routing_strategy();
        let plan = layout::autoroute::strategy::plan_autoroute_with_strategy(
            project,
            &brief,
            &profile,
            strategy.as_ref(),
        )
        .map_err(|e| e.to_string())?;
        let need_refill = (plan.refill_pours || refill_stale_fills) && has_fills;
        let (plan_ops, plan_report) = plan.into_operations_with_report(need_refill);
        ops = plan_ops;
        report = Some(plan_report);
    } else if refill_stale_fills && has_fills {
        ops.push(Operation::Fill(FillCommand::Refill {
            target: RefillTarget::Stale,
        }));
    }
    Ok((ops, report))
}

/// Apply a pre-planned reroute operation batch to `engine` atomically as a
/// single hosted undo step, strictly bound to `expected_revision` (`F5`).
///
/// If an intervening edit changed `engine.revision()`, returns an error
/// without mutating the document. If any operation in `ops` fails,
/// `Engine::apply_all_hosted` rolls back the entire batch leaving zero
/// partial reroute edits.
pub(crate) fn apply_reroute_batch(
    engine: &mut Engine,
    expected_revision: u64,
    ops: Vec<Operation>,
) -> Result<bool, String> {
    if engine.revision() != expected_revision {
        return Err(format!(
            "board changed before re-route could apply (expected revision {expected_revision}, now {})",
            engine.revision()
        ));
    }
    if ops.is_empty() {
        return Ok(false);
    }
    let evaluators = sparksmith_core::Evaluators {
        footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
        board: crate::pcb_editor::board_shape::host_evaluator(),
    };
    engine
        .apply_all_hosted(expected_revision, ops, evaluators)
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// Format an accurate user-facing toast `(level, message)` from an
/// [`sparksmith_core::layout::autoroute::AutorouteReport`] without ever
/// claiming full success when nets or connections remain open (`F5`).
pub(crate) fn reroute_outcome_toast(
    action_prefix: &str,
    refill_only_msg: &str,
    report: Option<&sparksmith_core::layout::autoroute::AutorouteReport>,
    refill_only: bool,
) -> (Level, String) {
    match report {
        Some(r) if r.nets_open > 0 || r.open_connections > 0 => {
            let routed = r.nets_routed;
            let total = r.nets_total.max(routed + r.nets_open);
            let open_nets = r.nets_open;
            let open_conns = r.open_connections;
            let net_noun = if open_nets == 1 { "net" } else { "nets" };
            let conn_noun = if open_conns == 1 {
                "connection"
            } else {
                "connections"
            };
            let detail = if open_nets > 0 && open_conns > 0 {
                format!("{open_nets} {net_noun} ({open_conns} {conn_noun}) still open")
            } else if open_nets > 0 {
                format!("{open_nets} {net_noun} still open")
            } else {
                format!("{open_conns} {conn_noun} still open")
            };
            let msg = if action_prefix.is_empty() {
                format!("Routed {routed} of {total} affected nets; {detail}")
            } else {
                format!("{action_prefix}: routed {routed} of {total} affected nets; {detail}")
            };
            (Level::Warning, msg)
        }
        Some(r) if r.nets_routed > 0 => {
            let n = r.nets_routed;
            let noun = if n == 1 { "net" } else { "nets" };
            let msg = if action_prefix.is_empty() {
                format!("Re-routed {n} affected {noun}")
            } else {
                format!("{action_prefix} and re-routed {n} affected {noun}")
            };
            (Level::Ok, msg)
        }
        Some(_) => {
            if refill_only {
                (Level::Ok, refill_only_msg.to_owned())
            } else if action_prefix.is_empty() {
                (Level::Info, "No affected nets needed re-routing".into())
            } else {
                (
                    Level::Info,
                    format!("{action_prefix}; no affected nets needed re-routing"),
                )
            }
        }
        None => {
            if refill_only {
                (Level::Ok, refill_only_msg.to_owned())
            } else if action_prefix.is_empty() {
                (Level::Info, "No affected nets needed re-routing".into())
            } else {
                (Level::Ok, action_prefix.to_owned())
            }
        }
    }
}

/// The interface's desktop state (`PcbEditor::interface`).
#[derive(Default)]
pub(super) struct InterfaceUi {
    shown: Option<Shown>,
    /// The selected datum, lit in Layout and 3D.
    pub(super) datum: Option<DatumId>,
    /// The datum whose row is under the pointer, and the frame.
    hover: Option<(DatumId, u64)>,
    /// The published design, once chosen.
    design: Option<PathBuf>,
    pub(super) review: Option<Review>,
    picking: Option<(Pick, std::sync::mpsc::Receiver<Option<PathBuf>>)>,
    /// Linking a linked design, which needs no preview.
    linking: Option<Running>,
    /// Background preview check for a watched linked design after an on-disk edit,
    /// carrying the unacknowledged file stamp that triggered it.
    reloading: Option<(
        AssemblyLinkId,
        Option<sparksmith_io::assembly_link::FileStamp>,
        Running,
    )>,
    /// Per-link queue of debounced file changes waiting for their review turn,
    /// so editing multiple linked designs inside the same debounce window queues
    /// every link without dropping any.
    pending_reloads: VecDeque<(AssemblyLinkId, sparksmith_io::assembly_link::FileStamp)>,
    /// Deferred reroute planning queued by "Update & Reroute".
    pending_reroute: Option<PendingReroute>,
    /// Completed atomic reroute batch waiting for the host to commit in one undo step.
    ready_reroute_batch: Option<PendingRerouteBatch>,
    /// Debounced multi-link file-mtime watcher for live change detection.
    watch: sparksmith_io::assembly_link::LinkedDesignWatch,
    /// A design file was just chosen: preview against it next frame.
    pending_preview: bool,
    /// A linked design file was just chosen: link it next frame.
    pending_link: Option<PathBuf>,
    /// The Board group was folded once, as the list starts.
    folded_board: bool,
}

/// The rule's words in the Automatic section.
fn rule_words(rule: AutoRule) -> &'static str {
    match rule {
        AutoRule::Board => "Board frame, faces and thickness",
        AutoRule::Outline => "Board outline",
        AutoRule::Cutouts => "Cutouts and slots",
        AutoRule::Holes => "Mounting holes",
        AutoRule::ExternalDatums => "Part openings and axes for the linked design",
        AutoRule::SideHeights => "Tallest part per side",
    }
}

pub(super) fn kind_words(kind: DatumKind) -> &'static str {
    match kind {
        DatumKind::Frame => "frame",
        DatumKind::Plane => "plane",
        DatumKind::Axis => "axis",
        DatumKind::Profile => "profile",
        DatumKind::Volume => "volume",
        DatumKind::Parameter => "parameter",
    }
}

fn kind_icon(kind: DatumKind) -> &'static str {
    match kind {
        DatumKind::Frame => "origin",
        DatumKind::Plane => "plane",
        DatumKind::Axis => "hole",
        DatumKind::Profile => "polygon",
        DatumKind::Volume => "bounding_solid",
        DatumKind::Parameter => "params",
    }
}

/// The group a live datum is listed under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Group {
    Board,
    Holes,
    Parts,
    NotExported,
}

impl Group {
    fn words(self) -> &'static str {
        match self {
            Self::Board => "Board",
            Self::Holes => "Holes",
            Self::Parts => "Parts",
            Self::NotExported => "Not exported",
        }
    }

    fn of(key: &InterfaceDatum) -> Self {
        match (&key.key.owner, key.key.role) {
            (_, DatumRole::Hole) => Self::Holes,
            (DatumOwner::Instance { .. }, _) => Self::Parts,
            _ => Self::Board,
        }
    }
}

/// What may be exported and is not, for the Board card: board parameters
/// and part datums the package does not mark for the linked design. A part's
/// frame and envelope are offered on its own Placement card.
pub(super) fn candidates(project: &Project, keys: &[InterfaceDatum]) -> Vec<Candidate> {
    let mut out = Vec::new();
    let exported_param = |name: &str| {
        keys.iter()
            .any(|k| k.key.role == DatumRole::BoardParameter && k.key.name.as_deref() == Some(name))
    };
    if let Some(sketch) = super::board_shape_ui::sketch_of(project) {
        for p in &sketch.parameters {
            if p.name.valid() && !exported_param(&p.name.0) {
                out.push(Candidate {
                    target: ExportTarget::BoardParameter {
                        name: p.name.clone(),
                    },
                    name: format!("Board parameter {}", p.name.0),
                    kind: DatumKind::Parameter,
                });
            }
        }
    }
    for placement in &project.placements {
        let instance = placement.instance;
        for d in sparksmith_core::interface::package::placed(project, instance) {
            if d.external || exported_datum(keys, instance, &d.name).is_some() {
                continue;
            }
            out.push(Candidate {
                name: part_datum_words(project, instance, &d.name),
                kind: d.geometry.kind(),
                target: ExportTarget::PackageDatum {
                    instance,
                    name: d.name,
                },
            });
        }
    }
    out
}

fn designator(project: &Project, instance: Id) -> String {
    project
        .instance(instance)
        .map_or_else(|| "A part".into(), |i| i.designator.clone())
}

fn part_datum_words(project: &Project, instance: Id, name: &DatumName) -> String {
    format!(
        "{} {}",
        designator(project, instance),
        name.0.replace('_', " ")
    )
}

/// The live datum exporting `instance`'s package datum `name`.
fn exported_datum<'a>(
    keys: &'a [InterfaceDatum],
    instance: Id,
    name: &DatumName,
) -> Option<&'a InterfaceDatum> {
    keys.iter().find(|k| {
        k.key.role == DatumRole::PartDatum
            && k.key.owner == DatumOwner::Instance { id: instance }
            && k.key.name.as_deref() == Some(name.0.as_str())
    })
}

/// The interface of `engine`'s document, for the card.
pub(super) fn shown(engine: &Engine) -> Result<Shown, String> {
    let project = engine.project();
    let list = datums::list(project).map_err(|e| crate::refusal::shown_error(&e))?;
    let keys = datums::table(project)
        .map_err(|e| crate::refusal::shown_error(&e))?
        .datums
        .clone();
    let candidates = candidates(project, &keys);
    Ok(Shown {
        revision: engine.revision(),
        assembly_link: assembly_link::status(project, FileCheck::NotChecked),
        list,
        keys,
        candidates,
    })
}

/// The file name of `path`, for a summary.
fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned())
}

/// A path as the link stores it, read against the project's folder when
/// relative. A relative path is kept `/`-separated; one written with `\`
/// (by a Windows build before that) reads the same. If a stored absolute path
/// no longer exists (e.g. the project folder was moved), falls back to a
/// sibling file of the same name beside the project when present.
pub(super) fn resolved(project: Option<&Path>, given: &str) -> PathBuf {
    let path = Path::new(given);
    match project.and_then(Path::parent) {
        Some(folder) if path.is_relative() && !folder.as_os_str().is_empty() => given
            .split(['/', '\\'])
            .filter(|part| !part.is_empty())
            .fold(folder.to_path_buf(), |path, part| path.join(part)),
        Some(folder) if !folder.as_os_str().is_empty() && !path.exists() => {
            if let Some(name) = path.file_name() {
                let sibling = folder.join(name);
                if sibling.exists() {
                    return sibling;
                }
            }
            path.to_path_buf()
        }
        _ => path.to_path_buf(),
    }
}

/// One shown line of the datum list.
#[derive(Clone, Debug)]
enum Item {
    Header(Group, usize),
    Datum(usize),
    Candidate(usize),
}

/// The list's lines: each group's header and, open, its rows.
fn items(shown: &Shown, folded: &std::collections::BTreeSet<RowKey>) -> Vec<(RowKey, Item)> {
    let mut out = Vec::new();
    for group in [Group::Board, Group::Holes, Group::Parts] {
        let rows: Vec<usize> = shown
            .keys
            .iter()
            .enumerate()
            .filter(|(_, k)| Group::of(k) == group)
            .map(|(i, _)| i)
            .collect();
        if rows.is_empty() {
            continue;
        }
        let key = RowKey::of(("interface-group", group));
        out.push((key, Item::Header(group, rows.len())));
        if folded.contains(&key) {
            continue;
        }
        for i in rows {
            if let Some(row) = shown.list.datums.get(i) {
                out.push((datum_key(row.id), Item::Datum(i)));
            }
        }
    }
    if !shown.candidates.is_empty() {
        let key = RowKey::of(("interface-group", Group::NotExported));
        out.push((
            key,
            Item::Header(Group::NotExported, shown.candidates.len()),
        ));
        if !folded.contains(&key) {
            for (i, c) in shown.candidates.iter().enumerate() {
                out.push((candidate_key(&c.target), Item::Candidate(i)));
            }
        }
    }
    out
}

pub(super) fn datum_key(id: DatumId) -> RowKey {
    RowKey::of(("datum", id))
}

fn candidate_key(target: &ExportTarget) -> RowKey {
    RowKey::of((
        "candidate",
        serde_json::to_string(target).unwrap_or_default(),
    ))
}

fn list_id() -> egui::Id {
    egui::Id::unique("pcb-interface-list")
}

pub(super) fn review_id() -> egui::Id {
    egui::Id::unique("pcb-interface-review")
}

/// A datum row's secondary text: its kind, slot and, for an automatic
/// datum, that a rule exports it.
fn secondary(row: &DatumRow) -> String {
    let auto = match row.source {
        DatumSource::Auto { .. } => " · automatic",
        DatumSource::User => "",
    };
    format!("{} · slot {}{auto}", kind_words(row.kind), row.slot.0)
}

fn badge(row: &DatumRow, published: bool) -> Option<(Level, &'static str)> {
    match row.status {
        DatumStatus::Lost => Some((Level::Error, "Lost")),
        DatumStatus::Inexact => Some((Level::Warning, "Inexact")),
        DatumStatus::Resolved if published && row.changed => Some((Level::Info, "Changed")),
        DatumStatus::Resolved => None,
    }
}

/// The publish preview's summary line.
pub(super) fn publish_summary(preview: &PublishPreview) -> String {
    let changed = preview
        .changes
        .iter()
        .filter(|c| c.change != sparksmith_core::interface::ChangeKind::Unchanged)
        .count();
    let datums = |n: usize| format!("{n} datum{}", if n == 1 { "" } else { "s" });
    match preview.from {
        None => format!("First publish · {}", datums(preview.changes.len())),
        Some(from) if from == preview.to => format!("Revision {from} · nothing changed"),
        Some(from) => format!(
            "Revision {from} → {} · {} changed",
            preview.to,
            datums(changed)
        ),
    }
}

/// The publish preview's blockers: each broken reference between the board
/// and the linked design (the publish waits until it is resolved), the
/// linked design features the dry run says would fail or lose a joint,
/// each confirmed to publish anyway, and those on a face that is not
/// exported, as warnings.
pub(super) fn publish_blockers(preview: &PublishPreview) -> Vec<ReviewLine> {
    // A broken reference between the board and the linked design: the
    // publish waits until it is resolved, so nothing acknowledges it.
    let mut lines: Vec<ReviewLine> = preview
        .blocked
        .iter()
        .map(|why| ReviewLine {
            level: Level::Error,
            title: why.clone(),
            ack: None,
            locate: false,
        })
        .collect();
    let Some(dry) = &preview.dry_run else {
        return lines;
    };
    let mut labels = std::collections::BTreeMap::new();
    for e in &dry.effects {
        *labels.entry(e.feature.as_str()).or_insert(0usize) += 1;
    }
    let label = |e: &sparksmith_core::interface::AssemblyEffect| match e.feature_id {
        Some(id) if labels.get(e.feature.as_str()).copied().unwrap_or_default() > 1 => {
            format!("{} (F{id})", e.feature)
        }
        _ => e.feature.clone(),
    };
    lines.extend(dry.effects.iter().filter_map(|e| match e.effect {
        EffectKind::Fails | EffectKind::JointUnsolved => Some(ReviewLine {
            level: Level::Error,
            title: e.message.clone(),
            ack: Some(format!(
                "Publish anyway: ‘{}’ will fail in SolidCraft",
                label(e)
            )),
            locate: false,
        }),
        EffectKind::UnexportedReference => Some(ReviewLine {
            level: Level::Warning,
            title: e.message.clone(),
            ack: None,
            locate: false,
        }),
        EffectKind::Moves => None,
    }));
    lines.extend(dry.warnings.iter().map(|warning| ReviewLine {
        level: Level::Warning,
        title: warning.clone(),
        ack: None,
        locate: false,
    }));
    lines
}

/// The publish preview's change groups: the datums that change, and the
/// linked design features that follow them.
pub(super) fn publish_groups(preview: &PublishPreview) -> Vec<ReviewGroup> {
    let lines: Vec<String> = preview
        .changes
        .iter()
        .filter(|c| c.change != sparksmith_core::interface::ChangeKind::Unchanged)
        .map(|c| c.summary.clone())
        .collect();
    let mut groups = vec![ReviewGroup {
        title: "Datums".into(),
        summary: String::new(),
        lines,
    }];
    if let Some(dry) = &preview.dry_run {
        groups.push(ReviewGroup {
            title: format!("Linked design · {}", file_name(&dry.linked_design)),
            summary: String::new(),
            lines: dry
                .effects
                .iter()
                .filter(|e| e.effect == EffectKind::Moves)
                .map(|e| e.message.clone())
                .collect(),
        });
    }
    groups
}

/// The linked design preview's summary, blockers and groups. When both
/// files changed, each item both changed is a blocker until `choices` (one
/// per conflict, in order) says which side wins, and the board's own
/// changes are a group of their own.
pub(super) fn assembly_content(
    preview: &AssemblyPreview,
    choices: &[Option<Side>],
) -> (String, Vec<ReviewLine>, Vec<ReviewGroup>) {
    if let Some(why) = &preview.refused {
        return (
            "The update would be refused".into(),
            vec![ReviewLine {
                level: Level::Error,
                title: why.clone(),
                ack: None,
                locate: false,
            }],
            Vec::new(),
        );
    }
    let moved = preview.objects.len();
    let open = preview
        .conflicts
        .iter()
        .enumerate()
        .filter(|(n, _)| choices.get(*n).copied().flatten().is_none())
        .count();
    let summary = if !preview.conflicts.is_empty() {
        let n = preview.conflicts.len();
        format!(
            "Both changed · {n} item{} to choose which side wins",
            if n == 1 { "" } else { "s" }
        )
    } else if !preview.board_changes.is_empty() {
        "Both changed · nothing both sides changed".into()
    } else if !preview.changed && moved == 0 {
        "The linked design is as the board last read it".into()
    } else if moved == 0 {
        "The linked design changed · nothing on the board moves".into()
    } else {
        format!(
            "The linked design changed · {moved} board object{} move",
            if moved == 1 { "" } else { "s" }
        )
    };
    let mut blockers: Vec<ReviewLine> = Vec::new();
    if open > 0 {
        blockers.push(ReviewLine {
            level: Level::Error,
            title: format!(
                "Choose which side wins for {open} item{} both changed",
                if open == 1 { "" } else { "s" }
            ),
            ack: None,
            locate: false,
        });
    }
    blockers.extend(
        preview
            .references
            .iter()
            .filter(|r| r.to != sparksmith_core::model::dimension::ReferenceStatus::Resolved)
            .map(|r| ReviewLine {
                level: Level::Warning,
                title: r.summary.clone(),
                ack: None,
                locate: false,
            }),
    );
    let mut groups = vec![
        ReviewGroup {
            title: "Board".into(),
            summary: String::new(),
            lines: preview.objects.iter().map(|o| o.summary.clone()).collect(),
        },
        ReviewGroup {
            title: "References".into(),
            summary: String::new(),
            lines: preview
                .references
                .iter()
                .map(|r| r.summary.clone())
                .collect(),
        },
    ];
    if let Some(impact) = &preview.copper_impact {
        let mut lines = Vec::new();
        if !impact.affected_net_names.is_empty() {
            lines.push(format!(
                "Affected nets: {}",
                impact.affected_net_names.join(", ")
            ));
        }
        if impact.affected_tracks > 0 {
            let n = impact.affected_tracks;
            lines.push(format!(
                "{n} track{} stretched or detached",
                if n == 1 { "" } else { "s" }
            ));
        }
        if impact.opened_airwires > 0 {
            let n = impact.opened_airwires;
            lines.push(format!(
                "{n} opened airwire{}",
                if n == 1 { "" } else { "s" }
            ));
        }
        if impact.stale_fills > 0 {
            let n = impact.stale_fills;
            lines.push(format!(
                "{n} stale copper fill{} to refill",
                if n == 1 { "" } else { "s" }
            ));
        }
        if impact.drc_delta != 0 {
            let sign = if impact.drc_delta > 0 { "+" } else { "" };
            lines.push(format!("Copper DRC delta: {sign}{}", impact.drc_delta));
        }
        lines.extend(impact.new_drc_findings.iter().cloned());
        groups.push(ReviewGroup {
            title: "Copper impact".into(),
            summary: impact.summary(),
            lines,
        });
    }
    if !preview.consumers.is_empty() {
        groups.push(ReviewGroup {
            title: "Linked design features".into(),
            summary: String::new(),
            lines: preview.consumers.clone(),
        });
    }
    if !preview.board_changes.is_empty() {
        groups.push(ReviewGroup {
            title: "Changed on the board".into(),
            summary: String::new(),
            lines: preview.board_changes.clone(),
        });
    }
    (summary, blockers, groups)
}

impl PcbEditor {
    /// The interface of the document now, computed once per revision.
    pub(super) fn interface_shown(&mut self, engine: &Engine) -> Option<&Shown> {
        if self
            .interface
            .shown
            .as_ref()
            .is_none_or(|s| s.revision != engine.revision())
        {
            self.interface.shown = shown(engine).ok();
        }
        self.interface.shown.as_ref()
    }

    /// The published design: the one chosen, where the project last
    /// published it (kept in the project, so it survives restarts), the
    /// linked design's, or `<project>-board.sc` beside a saved project.
    pub(super) fn design_path(&self, project: &Project) -> Option<PathBuf> {
        if let Some(path) = &self.interface.design {
            return Some(path.clone());
        }
        let file = self.project_path.as_deref();
        if let Some(path) = project
            .interface
            .published
            .as_ref()
            .and_then(|r| r.design_hint.as_deref())
        {
            return Some(resolved(file, path));
        }
        if let Some(link) = project.assembly_links.first() {
            return Some(resolved(file, &link.design_hint));
        }
        let file = file?;
        let stem = file.file_stem()?.to_string_lossy().into_owned();
        Some(file.with_file_name(format!("{stem}-board.sc")))
    }

    /// The datum lit as if selected: its row under the pointer, this frame
    /// or the last, or the selected one.
    fn hot_datum(&self, ctx: &egui::Context) -> Option<DatumId> {
        self.interface
            .hover
            .filter(|(_, frame)| frame + 1 >= ctx.cumulative_frame_nr())
            .map(|(id, _)| id)
            .or(self.interface.datum)
    }

    /// Whether the interface shows on the canvas: the Board card or a
    /// preview is open, or a part with datums is selected.
    fn interface_on_canvas(&self, project: &Project) -> bool {
        self.interface.review.is_some()
            || matches!(self.inspected(project), super::Inspected::Board)
    }

    /// The datums on the Layout canvas or in 3D, after the view is drawn.
    /// With `at_rest` off (the Layers menus' Board interface entry is
    /// off, as by default), only an interface being edited shows: the hovered or selected
    /// datum, and while a preview is docked the board's datums.
    pub(super) fn paint_datums(
        &mut self,
        ui: &Ui,
        painter: &egui::Painter,
        surface: &dyn super::dimensions::Surface,
        engine: &Engine,
        at_rest: bool,
    ) {
        let hot = self.hot_datum(ui.ctx());
        let board = self.interface.review.is_some()
            || (at_rest && self.interface_on_canvas(engine.project()));
        let selected: Vec<Id> = self
            .instance
            .into_iter()
            .chain(self.also.iter().copied())
            .collect();
        let Some(shown) = self.interface_shown(engine) else {
            return;
        };
        let rows: Vec<(&DatumRow, Look)> = shown
            .list
            .datums
            .iter()
            .zip(&shown.keys)
            .filter_map(|(row, key)| {
                let look = if hot == Some(row.id) {
                    Look::Hot
                } else {
                    Look::Quiet
                };
                let part = match key.key.owner {
                    DatumOwner::Instance { id } => at_rest && selected.contains(&id),
                    _ => false,
                };
                let shows =
                    look == Look::Hot || ((board || part) && !datum_paint::traces_the_board(row));
                shows.then_some((row, look))
            })
            .collect();
        datum_paint::paint(painter, surface, &rows);
    }

    /// Claim an atomic linked-design reroute batch ready to commit in one undo
    /// step (`F5`).
    pub fn take_reroute_batch(&mut self) -> Option<PendingRerouteBatch> {
        self.interface.ready_reroute_batch.take()
    }

    /// Take what the interface's requests gave back: an operation to apply
    /// now (a publish's record or a linked design's read), once per result.
    /// Deferred linked-design reroutes are planned off the UI thread against
    /// the confirmed update revision and exposed as one atomic batch via
    /// [`Self::take_reroute_batch`]. Watched linked-design changes always open
    /// the reviewed impact preview and are never applied silently.
    pub(super) fn interface_poll(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
    ) -> Option<Operation> {
        self.poll_picker();
        // Advance any deferred reroute/refill queued by "Update & Reroute" once
        // the preceding `assembly.record_update` has landed at its exact
        // expected revision.
        if let Some(pending) = self.interface.pending_reroute.take() {
            let rev = engine.revision();
            match pending.phase {
                PendingReroutePhase::WaitingForUpdate { wait_frames } => {
                    if rev == pending.expected_revision {
                        let confirmed = pending.expected_link_hash.as_ref().is_none_or(|hash| {
                            engine
                                .project()
                                .assembly_links
                                .iter()
                                .any(|l| l.id == pending.link_id && l.file_sha256 == *hash)
                        });
                        if !confirmed {
                            toast::post(
                                ctx,
                                Level::Warning,
                                "Skipped automatic re-route because the board changed before the linked update landed",
                                Vec::new(),
                            );
                        } else {
                            let project = engine.project().clone();
                            let affected_nets = pending.affected_nets.clone();
                            let refill_stale = pending.refill_stale;
                            let wake = ctx.clone();
                            let (tx, rx) = std::sync::mpsc::channel();
                            let spawned = std::thread::Builder::new()
                                .name("linked-update-reroute".into())
                                .spawn(sparksmith_core::library::standards::carried(move || {
                                    let res = plan_reroute_operations(
                                        &project,
                                        &affected_nets,
                                        refill_stale,
                                    );
                                    let _ = tx.send(res);
                                    wake.request_repaint();
                                }));
                            match spawned {
                                Ok(_) => {
                                    self.interface.pending_reroute = Some(PendingReroute {
                                        phase: PendingReroutePhase::Planning(rx),
                                        ..pending
                                    });
                                    ctx.request_repaint();
                                }
                                Err(err) => {
                                    toast::post(
                                        ctx,
                                        Level::Warning,
                                        format!(
                                            "Updated from linked design, but could not start re-route planner: {err}"
                                        ),
                                        Vec::new(),
                                    );
                                }
                            }
                        }
                    } else if rev > pending.expected_revision {
                        toast::post(
                            ctx,
                            Level::Warning,
                            "Updated from linked design, but skipped automatic re-route because the board changed before re-routing could run",
                            Vec::new(),
                        );
                    } else if rev == pending.base_revision && wait_frames < 2 {
                        self.interface.pending_reroute = Some(PendingReroute {
                            phase: PendingReroutePhase::WaitingForUpdate {
                                wait_frames: wait_frames + 1,
                            },
                            ..pending
                        });
                        ctx.request_repaint();
                    }
                    // Otherwise the update did not land (e.g. refused); drop silently.
                }
                PendingReroutePhase::Planning(rx) => {
                    if rev != pending.expected_revision {
                        toast::post(
                            ctx,
                            Level::Warning,
                            "Updated from linked design, but skipped automatic re-route because the board changed while planning",
                            Vec::new(),
                        );
                    } else {
                        match rx.try_recv() {
                            Ok(Ok((ops, report))) => {
                                let refill_only = report.is_none() && pending.refill_stale;
                                if ops.is_empty() {
                                    let (level, msg) = reroute_outcome_toast(
                                        "Updated from linked design",
                                        "Updated from linked design and refilled stale copper",
                                        report.as_ref(),
                                        false,
                                    );
                                    toast::post(ctx, level, msg, Vec::new());
                                } else {
                                    self.interface.ready_reroute_batch =
                                        Some(PendingRerouteBatch {
                                            expected_revision: pending.expected_revision,
                                            ops,
                                            report,
                                            refill_only,
                                        });
                                    ctx.request_repaint();
                                }
                            }
                            Ok(Err(err)) => {
                                toast::post(
                                    ctx,
                                    Level::Warning,
                                    format!(
                                        "Updated from linked design, but could not re-route affected nets: {err}"
                                    ),
                                    Vec::new(),
                                );
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => {
                                self.interface.pending_reroute = Some(PendingReroute {
                                    phase: PendingReroutePhase::Planning(rx),
                                    ..pending
                                });
                                ctx.request_repaint();
                            }
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                toast::post(
                                    ctx,
                                    Level::Warning,
                                    "Updated from linked design, but re-route planning stopped unexpectedly",
                                    Vec::new(),
                                );
                            }
                        }
                    }
                }
            }
        }
        if let Some((reloading_link, stamp, running)) = &mut self.interface.reloading
            && let Some(done) = running.poll()
        {
            let link_id = *reloading_link;
            let reviewed_stamp = *stamp;
            self.interface.reloading = None;
            if let Done::AssemblyAutoReload(result) = done {
                match result {
                    Ok(AutoReloadOutcome::Preview { link, preview }) => {
                        let choices = vec![None; preview.conflicts.len()];
                        let acked = vec![false; assembly_content(&preview, &choices).1.len()];
                        self.interface.review = Some(Review {
                            kind: ReviewKind::Assembly {
                                link,
                                preview: Some(*preview),
                                choices,
                                updating: false,
                                reroute_after: false,
                                reviewed_stamp,
                            },
                            running: None,
                            acked,
                            refusal: None,
                            replace_protected: None,
                            opening: true,
                        });
                        toast::post(
                            ctx,
                            Level::Info,
                            "Linked design changed — review impact to apply",
                            Vec::new(),
                        );
                    }
                    Ok(AutoReloadOutcome::Unchanged) => {
                        if let Some(s) = reviewed_stamp {
                            self.interface.watch.acknowledge_link(link_id, s);
                        } else if let Some(path) =
                            self.linked_design_path_for(engine.project(), link_id)
                        {
                            self.interface.watch.mark_link_synced(link_id, &path);
                        }
                    }
                    Err(why) => {
                        if let Some(s) = reviewed_stamp {
                            self.interface.watch.acknowledge_link(link_id, s);
                        }
                        toast::post(
                            ctx,
                            Level::Warning,
                            format!("Could not preview linked design change: {why}"),
                            Vec::new(),
                        );
                    }
                }
            }
        }
        if let Some(running) = &mut self.interface.linking
            && let Some(done) = running.poll()
        {
            self.interface.linking = None;
            match done {
                Done::AssemblyRead(Ok(operation)) => {
                    for link in &engine.project().assembly_links {
                        let path = resolved(self.project_path.as_deref(), &link.assembly_hint);
                        self.interface.watch.mark_link_synced(link.id, &path);
                    }
                    toast::post(ctx, Level::Ok, "Linked the design", Vec::new());
                    return Some(operation);
                }
                Done::AssemblyRead(Err(why))
                | Done::PublishPreview(Err(why))
                | Done::Published(Err(why))
                | Done::AssemblyPreview(Err(why)) => {
                    toast::post(
                        ctx,
                        Level::Error,
                        format!("Could not link: {why}"),
                        Vec::new(),
                    );
                }
                _ => {}
            }
        }
        // Poll all linked design files on disk when watching is enabled, queuing
        // every changed link by AssemblyLinkId (never dropping concurrent edits
        // or marking unreviewed stamps consumed).
        let links = &engine.project().assembly_links;
        if links.is_empty() {
            self.interface.watch.clear();
            self.interface.pending_reloads.clear();
        } else if !self.interface.watch.is_paused() {
            self.poll_watched_links_at(ctx, engine, std::time::Instant::now());
        }
        let review = self.interface.review.as_mut()?;
        let done = review.running.as_mut()?.poll()?;
        review.running = None;
        self.interface_done(ctx, engine, done)
    }

    /// A finished request's result, in the open review.
    fn interface_done(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        done: Done,
    ) -> Option<Operation> {
        let review = self.interface.review.as_mut()?;
        match (&mut review.kind, done) {
            (ReviewKind::Publish { preview, .. }, Done::PublishPreview(result)) => match result {
                Ok(p) => {
                    review.acked = vec![false; publish_blockers(&p).len()];
                    review.refusal = None;
                    review.replace_protected = None;
                    *preview = Some(p);
                }
                Err(why) => review.refusal = Some(why),
            },
            (ReviewKind::Publish { publishing, .. }, Done::Protected(why)) => {
                *publishing = false;
                review.refusal = Some(why);
                review.replace_protected = Some(false);
            }
            (ReviewKind::Publish { publishing, .. }, Done::Published(result)) => {
                *publishing = false;
                match result {
                    Ok((operation, revision)) => {
                        self.interface.review = None;
                        toast::post(
                            ctx,
                            Level::Ok,
                            format!("Published the board interface, revision {revision}"),
                            Vec::new(),
                        );
                        return Some(operation);
                    }
                    Err(why) => review.refusal = Some(why),
                }
            }
            (
                ReviewKind::Assembly {
                    preview, choices, ..
                },
                Done::AssemblyPreview(result),
            ) => match result {
                Ok(p) => {
                    *choices = vec![None; p.conflicts.len()];
                    review.acked = vec![false; assembly_content(&p, choices).1.len()];
                    review.refusal = None;
                    *preview = Some(p);
                }
                Err(why) => review.refusal = Some(why),
            },
            (
                ReviewKind::Assembly {
                    link,
                    preview,
                    updating,
                    reroute_after,
                    reviewed_stamp,
                    ..
                },
                Done::AssemblyRead(result),
            ) => {
                *updating = false;
                let link_id = *link;
                let stamp = *reviewed_stamp;
                let should_reroute = *reroute_after;
                let impact = preview.as_ref().and_then(|p| p.copper_impact.clone());
                match result {
                    Ok(operation) => {
                        self.interface.review = None;
                        if let Some(s) = stamp {
                            self.interface.watch.acknowledge_link(link_id, s);
                        } else if let Some(path) =
                            self.linked_design_path_for(engine.project(), link_id)
                        {
                            self.interface.watch.mark_link_synced(link_id, &path);
                        }
                        if should_reroute
                            && let Some(impact) = impact
                            && (!impact.affected_nets.is_empty() || impact.stale_fills > 0)
                        {
                            let expected_link_hash = match &operation {
                                Operation::Assembly(
                                    sparksmith_core::interface::assembly_link::AssemblyCommand::RecordUpdate {
                                        link,
                                        read,
                                        ..
                                    },
                                ) if *link == link_id => Some(read.file_sha256),
                                _ => None,
                            };
                            let base_revision = engine.revision();
                            self.interface.pending_reroute = Some(PendingReroute {
                                link_id,
                                expected_link_hash,
                                base_revision,
                                expected_revision: base_revision + 1,
                                affected_nets: impact.affected_nets,
                                refill_stale: impact.stale_fills > 0,
                                phase: PendingReroutePhase::WaitingForUpdate { wait_frames: 0 },
                            });
                            ctx.request_repaint();
                        } else {
                            toast::post(
                                ctx,
                                Level::Ok,
                                "Updated from the linked design",
                                Vec::new(),
                            );
                        }
                        return Some(operation);
                    }
                    Err(why) => {
                        *reroute_after = false;
                        review.refusal = Some(why);
                    }
                }
            }
            (_, other) => {
                review.refusal = Some(match other {
                    Done::PublishPreview(Err(w))
                    | Done::Published(Err(w))
                    | Done::AssemblyPreview(Err(w))
                    | Done::AssemblyRead(Err(w)) => w,
                    _ => "The request answered something else".into(),
                });
            }
        }
        None
    }

    /// Hand a finished request to the open review (tests).
    #[cfg(test)]
    pub(super) fn interface_answer(
        &mut self,
        ctx: &egui::Context,
        done: Done,
    ) -> Option<Operation> {
        if let Some(review) = &mut self.interface.review {
            review.running = None;
        }
        let dummy = Engine::placeholder();
        self.interface_done(ctx, &dummy, done)
    }

    /// A linked design just read for the open document: `operation` is
    /// what its record applies (tests).
    #[cfg(test)]
    pub(crate) fn stage_link(&mut self, operation: Operation) {
        let (sender, running) = Running::pending();
        let _ = sender.send(Done::AssemblyRead(Ok(operation)));
        self.interface.linking = Some(running);
    }

    /// Poll all watched links at `now`, enqueue every changed link by
    /// `AssemblyLinkId`, and start the next queued review preview when idle.
    pub(super) fn poll_watched_links_at(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        now: std::time::Instant,
    ) {
        let links = &engine.project().assembly_links;
        let file = self.project_path.as_deref();
        let watched: Vec<(AssemblyLinkId, PathBuf)> = links
            .iter()
            .take(MAX_ASSEMBLY_LINKS)
            .map(|l| (l.id, resolved(file, &l.assembly_hint)))
            .collect();
        self.interface
            .pending_reloads
            .retain(|(id, _)| links.iter().any(|l| l.id == *id));

        let events = self.interface.watch.poll_links_at(&watched, now);
        let mut any_debouncing = false;
        let active_reload = self
            .interface
            .reloading
            .as_ref()
            .map(|(id, s, _)| (*id, *s));
        let active_review = match self.interface.review.as_ref().map(|r| &r.kind) {
            Some(ReviewKind::Assembly {
                link,
                reviewed_stamp,
                ..
            }) => Some((*link, *reviewed_stamp)),
            _ => None,
        };

        for (id, ev) in events {
            match ev {
                sparksmith_io::assembly_link::WatchEvent::Changed(stamp) => {
                    if active_reload == Some((id, Some(stamp)))
                        || active_review == Some((id, Some(stamp)))
                    {
                        continue;
                    }
                    if let Some((_, queued_stamp)) = self
                        .interface
                        .pending_reloads
                        .iter_mut()
                        .find(|(qid, _)| *qid == id)
                    {
                        *queued_stamp = stamp;
                    } else {
                        self.interface.pending_reloads.push_back((id, stamp));
                    }
                }
                sparksmith_io::assembly_link::WatchEvent::Debouncing => {
                    any_debouncing = true;
                }
                sparksmith_io::assembly_link::WatchEvent::Idle => {}
            }
        }

        let mut triggered = false;
        if self.interface.review.is_none()
            && self.interface.linking.is_none()
            && self.interface.reloading.is_none()
        {
            while let Some((id, stamp)) = self.interface.pending_reloads.pop_front() {
                if let Some(link) = engine.project().assembly_link(id) {
                    let linked_path = resolved(file, &link.assembly_hint);
                    let design_path = resolved(file, &link.design_hint);
                    if let Some(running) = interface_host::start(
                        ctx,
                        engine,
                        self.project_path.clone(),
                        Job::AssemblyAutoReload {
                            link: id,
                            path: linked_path.to_string_lossy().into_owned(),
                            design: design_path.to_string_lossy().into_owned(),
                        },
                    ) {
                        self.interface.reloading = Some((id, Some(stamp), running));
                        triggered = true;
                        break;
                    }
                }
            }
        }
        if !triggered {
            if any_debouncing || !self.interface.pending_reloads.is_empty() {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs(1));
            }
        }
    }

    /// Stage a watched linked-design preview check result (tests).
    #[cfg(test)]
    pub(super) fn stage_auto_reload(
        &mut self,
        link: AssemblyLinkId,
        outcome: Result<AutoReloadOutcome, String>,
    ) {
        let (sender, running) = Running::pending();
        let _ = sender.send(Done::AssemblyAutoReload(outcome));
        self.interface.reloading = Some((link, None, running));
    }

    /// Replace the file watcher cadence for deterministic multi-link tests.
    #[cfg(test)]
    pub(super) fn set_test_watch(
        &mut self,
        watch: sparksmith_io::assembly_link::LinkedDesignWatch,
    ) {
        self.interface.watch = watch;
    }

    /// Queued link IDs awaiting their review turn (tests).
    #[cfg(test)]
    pub(super) fn pending_reload_ids(&self) -> Vec<AssemblyLinkId> {
        self.interface
            .pending_reloads
            .iter()
            .map(|(id, _)| *id)
            .collect()
    }

    /// Currently active reloading link ID, if any (tests).
    #[cfg(test)]
    pub(super) fn reloading_link_id(&self) -> Option<AssemblyLinkId> {
        self.interface.reloading.as_ref().map(|(id, _, _)| *id)
    }

    /// Complete the active reloading job with a staged test outcome while
    /// preserving its real watched `FileStamp` (tests).
    #[cfg(test)]
    pub(super) fn finish_reloading_for_test(&mut self, outcome: Result<AutoReloadOutcome, String>) {
        if let Some((link, stamp, _)) = self.interface.reloading.take() {
            let (sender, running) = Running::pending();
            let _ = sender.send(Done::AssemblyAutoReload(outcome));
            self.interface.reloading = Some((link, stamp, running));
        }
    }

    /// Whether live auto-reload of the linked design is paused (tests).
    #[cfg(test)]
    pub(super) fn interface_auto_reload_paused(&self) -> bool {
        self.interface.watch.is_paused()
    }

    /// Let the open review wait on `running` (tests).
    #[cfg(test)]
    pub(super) fn interface_hold(&mut self, running: Running) {
        if let Some(review) = &mut self.interface.review {
            review.running = Some(running);
        }
    }

    /// Choose the open publish preview's tier, as its Contents row does,
    /// and compute the preview again (tests).
    #[cfg(test)]
    pub(super) fn interface_set_tier(&mut self, ctx: &egui::Context, engine: &Engine, to: Tier) {
        if let Some(Review {
            kind: ReviewKind::Publish { tier, .. },
            ..
        }) = &mut self.interface.review
        {
            *tier = to;
        }
        self.preview_publish(ctx, engine);
    }

    /// Whether the open publish preview is publishing (tests).
    #[cfg(test)]
    pub(super) fn interface_publishing(&self) -> bool {
        matches!(
            self.interface.review.as_ref().map(|r| &r.kind),
            Some(ReviewKind::Publish {
                publishing: true,
                ..
            })
        )
    }

    /// Whether a request of the open review is running.
    #[cfg(test)]
    pub(super) fn interface_waiting(&self) -> bool {
        self.interface
            .review
            .as_ref()
            .is_some_and(|r| r.running.is_some())
    }

    fn poll_picker(&mut self) {
        let Some((pick, receiver)) = &self.interface.picking else {
            return;
        };
        let pick = *pick;
        match receiver.try_recv() {
            Ok(path) => {
                self.interface.picking = None;
                if let Some(path) = path {
                    match pick {
                        Pick::Design => {
                            self.interface.design = Some(path);
                            // The comparison is with the file now chosen.
                            if let Some(review) = &mut self.interface.review {
                                review.refusal = None;
                                if let ReviewKind::Publish { preview, .. } = &mut review.kind {
                                    *preview = None;
                                }
                            }
                            self.interface.pending_preview = true;
                        }
                        Pick::LinkedDesign => self.interface.pending_link = Some(path),
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.interface.picking = None,
        }
    }

    fn start_pick(&mut self, ctx: &egui::Context, pick: Pick, proposed: Option<&Path>) {
        if self.interface.picking.is_some() {
            return;
        }
        let mut dialog =
            crate::file_picker::dialog(ctx).add_filter("SolidCraft design", &["sc", "solidcraft"]);
        if let Some(folder) = proposed.and_then(Path::parent) {
            dialog = dialog.set_directory(folder);
        }
        let (dialog, kind) = match pick {
            Pick::Design => {
                let name = proposed
                    .and_then(Path::file_name)
                    .map_or_else(|| "board.sc".into(), |n| n.to_string_lossy().into_owned());
                (
                    dialog
                        .set_title("Publish the board interface as")
                        .set_file_name(name),
                    crate::file_picker::DialogKind::SaveFile,
                )
            }
            Pick::LinkedDesign => (
                dialog.set_title("Choose the linked design"),
                crate::file_picker::DialogKind::PickFile,
            ),
        };
        let saves = matches!(pick, Pick::Design);
        if let Ok(receiver) = crate::file_picker::spawn_pick_then(
            ctx,
            dialog,
            kind,
            "sparksmith-interface-picker",
            move |picked| {
                if saves {
                    picked.map(crate::file_ui::chosen)
                } else {
                    picked
                }
            },
        ) {
            self.interface.picking = Some((pick, receiver));
        }
    }

    /// Open the publish preview, and compute it.
    pub(super) fn open_publish(&mut self, ctx: &egui::Context, engine: &Engine) {
        let tier = engine
            .project()
            .interface
            .published
            .as_ref()
            .map_or(Tier::Mechanical, |r| r.tier);
        self.interface.review = Some(Review {
            kind: ReviewKind::Publish {
                tier,
                preview: None,
                publishing: false,
            },
            running: None,
            acked: Vec::new(),
            refusal: None,
            replace_protected: None,
            opening: true,
        });
        self.preview_publish(ctx, engine);
    }

    fn preview_publish(&mut self, ctx: &egui::Context, engine: &Engine) {
        let project = engine.project();
        let design = self.design_path(project);
        let linked_design = self.linked_design_path(project);
        let project_path = self.project_path.clone();
        let Some(review) = &mut self.interface.review else {
            return;
        };
        let ReviewKind::Publish { tier, preview, .. } = &mut review.kind else {
            return;
        };
        *preview = None;
        let params = PublishPreviewParams {
            tier: Some(*tier),
            // The destination, even before its first publish: the
            // preview's token binds where it publishes (review §18).
            path: design
                .filter(|d| d.exists() || d.parent().is_some_and(|f| f.is_dir()))
                .map(|d| d.to_string_lossy().into_owned().into()),
            assembly_path: linked_design.map(|e| e.to_string_lossy().into_owned().into()),
        };
        review.running =
            interface_host::start(ctx, engine, project_path, Job::PublishPreview(params));
    }

    /// The linked design file for `link_id`, resolved against the project's folder.
    fn linked_design_path_for(
        &self,
        project: &sparksmith_core::Project,
        link_id: AssemblyLinkId,
    ) -> Option<PathBuf> {
        project
            .assembly_link(link_id)
            .map(|l| resolved(self.project_path.as_deref(), &l.assembly_hint))
    }

    /// The primary linked design file (for publish dry-runs), resolved against
    /// the project's folder.
    fn linked_design_path(&self, project: &sparksmith_core::Project) -> Option<PathBuf> {
        project
            .assembly_links
            .first()
            .map(|l| resolved(self.project_path.as_deref(), &l.assembly_hint))
    }

    /// Open the linked design preview for the first linked design, and compute it.
    #[cfg(test)]
    pub(super) fn open_assembly(&mut self, ctx: &egui::Context, engine: &Engine) {
        if let Some(link) = engine.project().assembly_links.first() {
            self.open_assembly_link(ctx, engine, link.id);
        }
    }

    /// Open the linked design preview for a specific `link_id`, and compute it.
    pub(super) fn open_assembly_link(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        link_id: AssemblyLinkId,
    ) {
        let project = engine.project();
        let Some(link) = project.assembly_link(link_id) else {
            return;
        };
        let file = self.project_path.as_deref();
        let params = PreviewParams {
            link: Some(link.id),
            path: resolved(file, &link.assembly_hint)
                .to_string_lossy()
                .into_owned()
                .into(),
            design: resolved(file, &link.design_hint)
                .to_string_lossy()
                .into_owned()
                .into(),
        };
        let running = interface_host::start(
            ctx,
            engine,
            self.project_path.clone(),
            Job::AssemblyPreview(params),
        );
        self.interface.review = Some(Review {
            kind: ReviewKind::Assembly {
                link: link.id,
                preview: None,
                choices: Vec::new(),
                updating: false,
                reroute_after: false,
                reviewed_stamp: None,
            },
            running,
            acked: Vec::new(),
            refusal: None,
            replace_protected: None,
            opening: true,
        });
    }

    /// Link the linked design at `path` to the published design (supporting
    /// multiple simultaneous links up to `MAX_ASSEMBLY_LINKS`).
    fn link_linked_design(&mut self, ctx: &egui::Context, engine: &Engine, path: &Path) {
        let Some(design) = self.design_path(engine.project()) else {
            return;
        };
        let params = UpdateParams {
            link: None,
            label: None,
            path: path.to_string_lossy().into_owned().into(),
            design: design.to_string_lossy().into_owned().into(),
            expect_hash: None,
            resolve: Vec::new(),
            expected_revision: engine.revision(),
        };
        self.interface.linking = interface_host::start(
            ctx,
            engine,
            self.project_path.clone(),
            Job::AssemblyLink(params),
        );
    }

    /// INTERFACE, in the Board card: status, linked design, publish, the datum
    /// list and the automatic rules.
    pub(super) fn interface_section(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Operation> {
        let ctx = ui.ctx().clone();
        if self.interface.pending_preview {
            self.interface.pending_preview = false;
            self.preview_publish(&ctx, engine);
        }
        if let Some(path) = self.interface.pending_link.take() {
            self.link_linked_design(&ctx, engine, &path);
        }
        let project = engine.project();
        let design = self.design_path(project);
        let shown = self.interface_shown(engine)?.clone();
        let state = State::of(&shown.list, &shown.assembly_link);
        let mut operation = None;
        let mut publish = false;
        let mut update_link: Option<AssemblyLinkId> = None;
        let mut link = false;
        let user_count = shown
            .list
            .datums
            .iter()
            .filter(|d| d.source == DatumSource::User)
            .count();
        let auto_count = shown
            .list
            .datums
            .iter()
            .filter(|d| matches!(d.source, DatumSource::Auto { .. }))
            .count();
        let only_auto_board = user_count == 0
            && auto_count > 0
            && shown.candidates.is_empty()
            && shown.keys.iter().all(|k| Group::of(k) == Group::Board);
        let linking = self.interface.linking.is_some();
        kit::section(
            ui,
            "pcb-interface",
            "Interface",
            true,
            (user_count > 0).then_some(user_count),
            |ui| {
                kit::row(ui, "Status", |ui| {
                    kit::state_chip(ui, state.level(), &state.words());
                });
                kit::row(ui, "Published", |ui| {
                    let summary = match (&design, shown.list.published) {
                        (Some(d), Some(_)) => file_name(&d.to_string_lossy()),
                        (_, None) => "Not yet".into(),
                        (None, Some(_)) => "Save the project to choose a file".into(),
                    };
                    publish = kit::summary_row(ui, &summary, Some("Publish…"));
                });
                if project.assembly_links.is_empty() {
                    kit::row(ui, "Linked design", |ui| {
                        if linking {
                            kit::summary_row(ui, "Reading the linked design…", None);
                        } else if shown.list.published.is_none() {
                            kit::summary_row(ui, "Publish first to link a design", None);
                        } else {
                            link = kit::summary_row(ui, "No linked design", Some("Link…"));
                        }
                    });
                } else {
                    for (idx, l) in project.assembly_links.iter().enumerate() {
                        let row_label = if !l.label.is_empty() {
                            l.label.as_str()
                        } else {
                            "Linked design"
                        };
                        ui.push_id(("assembly-link", l.id.0, idx), |ui| {
                            kit::row(ui, row_label, |ui| {
                                let status_tail = if self
                                    .interface
                                    .reloading
                                    .as_ref()
                                    .is_some_and(|(id, _, _)| *id == l.id)
                                {
                                    "Checking changes…"
                                } else if self.interface.watch.is_link_paused(l.id) {
                                    "Auto-reload paused"
                                } else {
                                    shown.assembly_link.words.as_str()
                                };
                                let summary =
                                    format!("{} · {}", file_name(&l.assembly_hint), status_tail);
                                ui.horizontal(|ui| {
                                    if kit::summary_row(ui, &summary, Some("Update…")) {
                                        update_link = Some(l.id);
                                    }
                                    if sparksmith_ui::ui_kit::button(
                                        ui,
                                        "Unlink",
                                        sparksmith_ui::ui_kit::Button::Small,
                                    )
                                    .on_hover_text("Detach this linked SolidCraft enclosure")
                                    .clicked()
                                    {
                                        operation = Some(Operation::Assembly(
                                            sparksmith_core::interface::assembly_link::AssemblyCommand::Unlink {
                                                link: l.id,
                                            },
                                        ));
                                    }
                                });
                            });
                        });
                    }
                    if linking {
                        kit::row(ui, "Add linked design", |ui| {
                            kit::summary_row(ui, "Reading the linked design…", None);
                        });
                    } else if shown.list.published.is_some()
                        && project.assembly_links.len() < MAX_ASSEMBLY_LINKS
                    {
                        kit::row(ui, "Add linked design", |ui| {
                            let summary = format!(
                                "{} of {MAX_ASSEMBLY_LINKS} linked",
                                project.assembly_links.len()
                            );
                            if kit::summary_row(ui, &summary, Some("Link…")) {
                                link = true;
                            }
                        });
                    }
                    let mut auto_reload = !self.interface.watch.is_paused();
                    if kit::check_row(ui, "Auto-reload linked design", &mut auto_reload) {
                        self.interface.watch.set_paused(!auto_reload);
                    }
                }
                if only_auto_board {
                    kit::value_row(ui, "Datums", &format!("{auto_count} automatic"));
                } else {
                    operation = self.datum_list(ui, project, &shown);
                }
                kit::section(ui, "pcb-interface-auto", "Automatic", false, None, |ui| {
                    for rule in shown.list.rules {
                        let mut on = rule.on;
                        if kit::check_row(ui, rule_words(rule.rule), &mut on) {
                            operation = Some(Operation::Interface(InterfaceCommand::Auto {
                                rule: rule.rule,
                                on,
                            }));
                        }
                    }
                });
            },
        );
        if publish {
            self.open_publish(&ctx, engine);
        }
        if let Some(link_id) = update_link {
            self.open_assembly_link(&ctx, engine, link_id);
        }
        if link {
            let proposed = design.clone();
            self.start_pick(&ctx, Pick::LinkedDesign, proposed.as_deref());
        }
        operation
    }

    /// The datums as a list: exported ones by group with Unexport, then
    /// what may be exported with Export.
    fn datum_list(&mut self, ui: &mut Ui, project: &Project, shown: &Shown) -> Option<Operation> {
        let id = list_id();
        let ctx = ui.ctx().clone();
        let mut state = ListState::load(&ctx, id);
        let wanted = self.interface.datum.map(datum_key);
        if state.selection.iter().next().copied() != wanted {
            state.selection = wanted.into_iter().collect();
        }
        // The board's own datums start folded, so the parts' show.
        if !self.interface.folded_board {
            self.interface.folded_board = true;
            state
                .folded
                .insert(RowKey::of(("interface-group", Group::Board)));
        }
        let folded = state.folded.clone();
        state.store(&ctx, id);
        let items = items(shown, &folded);
        if items.is_empty() {
            list::view::empty(
                ui,
                "Nothing exported",
                "Turn on an automatic rule below, or export a part's datum from its card",
            );
            return None;
        }
        let names: Vec<String> = items
            .iter()
            .map(|(_, item)| match item {
                Item::Header(g, _) => g.words().to_owned(),
                Item::Datum(i) => shown
                    .list
                    .datums
                    .get(*i)
                    .map_or_else(String::new, |r| r.name.clone()),
                Item::Candidate(i) => shown
                    .candidates
                    .get(*i)
                    .map_or_else(String::new, |c| c.name.clone()),
            })
            .collect();
        let secondaries: Vec<String> = items
            .iter()
            .map(|(_, item)| match item {
                Item::Datum(i) => shown.list.datums.get(*i).map(secondary).unwrap_or_default(),
                Item::Candidate(i) => shown
                    .candidates
                    .get(*i)
                    .map(|c| kind_words(c.kind).to_owned())
                    .unwrap_or_default(),
                Item::Header(..) => String::new(),
            })
            .collect();
        let labels: Vec<String> = items
            .iter()
            .zip(&names)
            .map(|((_, item), name)| match item {
                Item::Datum(_) => format!("Stop exporting {name}"),
                Item::Candidate(_) => format!("Export {name} to the linked design"),
                Item::Header(..) => String::new(),
            })
            .collect();
        let lines: Vec<Line<'_>> = {
            let mut parent = None;
            items
                .iter()
                .zip(&names)
                .map(|((key, item), name)| match item {
                    Item::Header(..) => {
                        parent = Some(*key);
                        Line::header(*key, name, folded.contains(key))
                    }
                    _ => match parent {
                        Some(p) => Line::item(*key, name).under(p),
                        None => Line::item(*key, name),
                    },
                })
                .collect()
        };
        let published = shown.list.published.is_some();
        let view = ListView {
            multiple: false,
            delete: true,
            ..list::new_view(
                id,
                "Interface datums",
                Layout::Bounded {
                    rows: kit::LIST_MAX_ROWS,
                },
            )
        };
        let cols = Columns::default();
        let out = view.show(ui, &lines, |ui, rect, line, cx| {
            let at = items.iter().position(|(k, _)| *k == line.key);
            let item = at.and_then(|i| items.get(i)).map(|(_, item)| item.clone());
            let name = at.and_then(|i| names.get(i)).map_or("", String::as_str);
            let parts = [name];
            match item {
                Some(Item::Header(_, n)) => {
                    let response = list::row::header(
                        ui,
                        cx.id,
                        rect,
                        line.key,
                        name,
                        n,
                        line.fold == list::Fold::Folded,
                        cx.cursor,
                    );
                    list::RowResponse {
                        clicked: response.clicked(),
                        double_clicked: false,
                        hovered: response.hovered(),
                        fold: false,
                        action: None,
                        grip: None,
                        value_rect: rect,
                        response,
                    }
                }
                Some(item) => {
                    let label = at.and_then(|i| labels.get(i)).map_or("", String::as_str);
                    let (actions, kind, row_badge) = match &item {
                        Item::Datum(i) => {
                            let row = shown.list.datums.get(*i);
                            let user = row.is_some_and(|r| r.source == DatumSource::User);
                            (
                                if user {
                                    vec![Action::text("Unexport", label)]
                                } else {
                                    Vec::new()
                                },
                                row.map(|r| r.kind),
                                row.and_then(|r| badge(r, published)),
                            )
                        }
                        Item::Candidate(i) => (
                            vec![Action::text("Export", label)],
                            shown.candidates.get(*i).map(|c| c.kind),
                            None,
                        ),
                        Item::Header(..) => (Vec::new(), None, None),
                    };
                    let mut row = Row::new(line.key, &parts);
                    row.depth = 1;
                    row.fold_slot = true;
                    row.icon = kind.map(kind_icon);
                    row.secondary = at.and_then(|i| secondaries.get(i)).map(String::as_str);
                    row.badge = row_badge;
                    row.actions = &actions;
                    row.selected = cx.selected;
                    row.cursor = cx.cursor;
                    row.role = egui::Role::TreeItem;
                    list::row::paint(ui, cx.id, rect, &row, &cols)
                }
                None => list::row::paint(ui, cx.id, rect, &Row::new(line.key, &parts), &cols),
            }
        });
        let item_of = |k: &RowKey| items.iter().find(|(x, _)| x == k).map(|(_, i)| i.clone());
        let mut operation = None;
        let act = |item: Item| -> Option<Operation> {
            match item {
                Item::Datum(i) => shown
                    .list
                    .datums
                    .get(i)
                    .filter(|r| r.source == DatumSource::User)
                    .map(|r| Operation::Interface(InterfaceCommand::Unexport { datum: r.id })),
                Item::Candidate(i) => shown.candidates.get(i).map(|c| {
                    Operation::Interface(InterfaceCommand::Export {
                        target: c.target.clone(),
                        name: None,
                    })
                }),
                Item::Header(..) => None,
            }
        };
        for effect in &out.effects {
            match effect {
                Effect::Selected => {
                    self.interface.datum = out
                        .state
                        .selection
                        .iter()
                        .next()
                        .and_then(&item_of)
                        .and_then(|item| match item {
                            Item::Datum(i) => shown.list.datums.get(i).map(|r| r.id),
                            _ => None,
                        });
                }
                Effect::Activate(k) => {
                    if let Some(item @ Item::Candidate(_)) = item_of(k) {
                        operation = act(item);
                    }
                }
                Effect::Delete(gone) => {
                    if let Some(item @ Item::Datum(_)) = gone.first().and_then(&item_of) {
                        operation = act(item);
                    }
                }
                _ => {}
            }
        }
        for (k, _) in &out.actions {
            if let Some(item) = item_of(k) {
                operation = act(item);
            }
        }
        self.interface.hover = out
            .hovered
            .and_then(|k| item_of(&k))
            .and_then(|item| match item {
                Item::Datum(i) => shown.list.datums.get(i).map(|r| r.id),
                _ => None,
            })
            .map(|id| (id, ctx.cumulative_frame_nr()));
        let _ = project;
        operation
    }

    /// INTERFACE, in the Placement card: the part's frame, envelope and
    /// package datums, each marked for export or not. A datum the package
    /// marks for the linked design is exported by its rule.
    pub(super) fn interface_part_section(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
        instance: Id,
    ) -> Option<Operation> {
        let project = engine.project();
        let shown = self.interface_shown(engine)?.clone();
        let find = |role: DatumRole| {
            shown.keys.iter().find(|k| {
                k.key.role == role && k.key.owner == DatumOwner::Instance { id: instance }
            })
        };
        let package = sparksmith_core::interface::package::placed(project, instance);
        let mut rows: Vec<(String, ExportTarget, Option<&InterfaceDatum>)> = vec![
            (
                "Frame".into(),
                ExportTarget::PartFrame { instance },
                find(DatumRole::PartFrame),
            ),
            (
                "Envelope".into(),
                ExportTarget::PartEnvelope { instance },
                find(DatumRole::PartEnvelope),
            ),
        ];
        for d in &package {
            let mut name = d.name.0.replace('_', " ");
            if let Some(first) = name.get(..1) {
                name = first.to_uppercase() + name.get(1..).unwrap_or_default();
            }
            rows.push((
                name,
                ExportTarget::PackageDatum {
                    instance,
                    name: d.name.clone(),
                },
                exported_datum(&shown.keys, instance, &d.name),
            ));
        }
        let exported = rows.iter().filter(|r| r.2.is_some()).count();
        let summary = match exported {
            0 => "Nothing exported".to_owned(),
            n => format!("{n} exported"),
        };
        let mut operation = None;
        kit::summary_section(
            ui,
            "pcb-part-interface",
            "Interface",
            false,
            &summary,
            |ui| {
                for (label, target, datum) in &rows {
                    match datum {
                        Some(d) if matches!(d.source, DatumSource::Auto { .. }) => {
                            kit::value_row(ui, label, "Exported automatically");
                        }
                        _ => {
                            let mut on = datum.is_some();
                            if kit::check_row(ui, label, &mut on) {
                                operation = Some(Operation::Interface(match datum {
                                    Some(d) => InterfaceCommand::Unexport { datum: d.id },
                                    None => InterfaceCommand::Export {
                                        target: target.clone(),
                                        name: None,
                                    },
                                }));
                            }
                        }
                    }
                }
                kit::note(ui, "Exported datums are what a linked design may reference");
            },
        );
        operation
    }

    /// The docked preview, the whole subject slot while it is open.
    pub(super) fn interface_review_slot(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
    ) -> CardResponse<Operation> {
        let ctx = ui.ctx().clone();
        if self.interface.pending_preview {
            self.interface.pending_preview = false;
            self.preview_publish(&ctx, engine);
        }
        let design = self.design_path(engine.project());
        // The linked design the preview dry-ran, which the publish names.
        let linked_design = self.linked_design_path(engine.project());
        let Some(mut review) = self.interface.review.take() else {
            return CardResponse::output(None);
        };
        let mut action = None;
        let mut recompute = false;
        let mut choose = false;
        let mut close = false;
        let mut start: Option<Job> = None;
        let opening = review.opening;
        review.opening = false;
        let waiting = review.running.is_some();
        match &mut review.kind {
            ReviewKind::Publish {
                tier,
                preview,
                publishing,
            } => {
                let title = "Publish interface";
                let mut tier_changed = false;
                let mut inputs = |ui: &mut Ui| {
                    let options = [
                        (Tier::Interface, "Interface only".to_owned()),
                        (
                            Tier::Mechanical,
                            "Interface and mechanical bodies".to_owned(),
                        ),
                        (
                            Tier::Full,
                            "Interface, mechanical bodies and copper".to_owned(),
                        ),
                    ];
                    if kit::choice_row(ui, "Contents", tier, &options) {
                        tier_changed = true;
                    }
                    kit::row(ui, "File", |ui| {
                        let summary = design.as_ref().map_or_else(
                            || "Choose where to publish".to_owned(),
                            |d| file_name(&d.to_string_lossy()),
                        );
                        choose = kit::summary_row(ui, &summary, Some("Choose…"));
                    });
                    if let Some(replace) = &mut review.replace_protected {
                        kit::check_row(ui, "Replace write-protected files", replace);
                    }
                };
                match (preview.as_ref(), waiting) {
                    (Some(p), false) => {
                        // A Full publish exports the copper too.
                        let copper =
                            p.tier == Tier::Full && p.document_revision != engine.revision();
                        let stale = copper || !engine.still_at(p.document_revision);
                        let summary = publish_summary(p);
                        let mut blockers = publish_blockers(p);
                        let groups = publish_groups(p);
                        let no_file = design.is_none();
                        if no_file {
                            blockers.push(ReviewLine {
                                level: Level::Error,
                                title: "Save the project, or choose a file, to publish".into(),
                                ack: None,
                                locate: false,
                            });
                        }
                        review.acked.resize(blockers.len(), false);
                        let panel = ReviewPanel {
                            id: review_id(),
                            icon: "export",
                            title,
                            summary: &summary,
                            stale,
                            blockers: &blockers,
                            after: &[],
                            groups: &groups,
                            apply: "Publish",
                            destructive: false,
                        };
                        action = panel.show_with(
                            ui,
                            &mut review.acked,
                            review.refusal.as_deref(),
                            &mut inputs,
                        );
                        if action == Some(ReviewAction::Apply) {
                            match &design {
                                Some(path) => {
                                    *publishing = true;
                                    review.refusal = None;
                                    // Bound to what the preview showed:
                                    // its token and linked design.
                                    start = Some(Job::Publish(PublishParams {
                                        path: path.to_string_lossy().into_owned().into(),
                                        tier: *tier,
                                        expected_revision: engine.revision(),
                                        assembly_path: linked_design
                                            .as_ref()
                                            .map(|e| e.to_string_lossy().into_owned().into()),
                                        token: p.token.clone(),
                                        write_anyway: false,
                                        replace_write_protected: review
                                            .replace_protected
                                            .unwrap_or_default(),
                                    }));
                                }
                                None => choose = true,
                            }
                        }
                    }
                    _ => {
                        let status = if *publishing {
                            "Building and writing the design…"
                        } else if waiting {
                            "Comparing with the last publish…"
                        } else {
                            "The preview could not be made"
                        };
                        let footer = waiting_panel(
                            ui,
                            title,
                            "Publish",
                            status,
                            review.refusal.as_deref().filter(|_| !waiting),
                            opening,
                            &mut recompute,
                            &mut inputs,
                        );
                        if footer == Some(DialogAction::Cancel) {
                            close = true;
                        }
                    }
                }
                if tier_changed {
                    recompute = true;
                }
            }
            ReviewKind::Assembly {
                link,
                preview,
                choices,
                updating,
                reroute_after,
                reviewed_stamp: _,
            } => {
                let target_link = engine.project().assembly_link(*link);
                let title_owned = match target_link {
                    Some(l) if !l.label.is_empty() => {
                        format!("Update from linked design · {}", l.label)
                    }
                    Some(l) if engine.project().assembly_links.len() > 1 => {
                        format!(
                            "Update from linked design · {}",
                            file_name(&l.assembly_hint)
                        )
                    }
                    _ => "Update from linked design".into(),
                };
                let title = title_owned.as_str();
                match (preview.as_ref(), waiting) {
                    (Some(p), false) => {
                        let stale = !engine.still_at(p.document_revision);
                        let (summary, blockers, groups) = assembly_content(p, choices);
                        review.acked.resize(blockers.len(), false);
                        let can_apply =
                            crate::kit::review::apply_gate(stale, &blockers, &review.acked)
                                .is_none();
                        let mut apply_and_reroute = false;
                        let panel = ReviewPanel {
                            id: review_id(),
                            icon: "update",
                            title,
                            summary: &summary,
                            stale,
                            blockers: &blockers,
                            after: &[],
                            groups: &groups,
                            apply: "Apply Update",
                            destructive: false,
                        };
                        action = panel.show_with(
                            ui,
                            &mut review.acked,
                            review.refusal.as_deref(),
                            |ui| {
                                conflict_choices(ui, &p.conflicts, choices);
                                if let Some(impact) = &p.copper_impact {
                                    kit::value_row(ui, "Copper impact", &impact.summary());
                                    if can_apply
                                        && (!impact.affected_nets.is_empty()
                                            || impact.stale_fills > 0)
                                    {
                                        kit::row(ui, "", |ui| {
                                            if sparksmith_ui::ui_kit::button(
                                                ui,
                                                "Update & Reroute",
                                                sparksmith_ui::ui_kit::Button::Normal,
                                            )
                                            .clicked()
                                            {
                                                apply_and_reroute = true;
                                            }
                                        });
                                    }
                                }
                            },
                        );
                        if (action == Some(ReviewAction::Apply) || apply_and_reroute)
                            && let Some(target) = target_link
                        {
                            let resolve = resolutions(&p.conflicts, choices);
                            let file = self.project_path.as_deref();
                            *updating = true;
                            *reroute_after = apply_and_reroute;
                            review.refusal = None;
                            start = Some(Job::AssemblyUpdate(UpdateParams {
                                link: Some(target.id),
                                label: None,
                                path: resolved(file, &target.assembly_hint)
                                    .to_string_lossy()
                                    .into_owned()
                                    .into(),
                                design: resolved(file, &target.design_hint)
                                    .to_string_lossy()
                                    .into_owned()
                                    .into(),
                                expect_hash: Some(p.expect_hash.to_string()),
                                resolve,
                                expected_revision: engine.revision(),
                            }));
                        }
                    }
                    _ => {
                        let status = if *updating {
                            "Reading the linked design and updating…"
                        } else if waiting {
                            "Reading the linked design…"
                        } else {
                            "The preview could not be made"
                        };
                        if waiting_panel(
                            ui,
                            title,
                            "Apply Update",
                            status,
                            review.refusal.as_deref().filter(|_| !waiting),
                            opening,
                            &mut recompute,
                            |_| {},
                        ) == Some(DialogAction::Cancel)
                        {
                            close = true;
                        }
                    }
                }
            }
        }
        match action {
            Some(ReviewAction::Cancel) => close = true,
            Some(ReviewAction::Recompute) => recompute = true,
            Some(ReviewAction::CopyReport) => {
                ctx.copy_text(report(&review));
            }
            _ => {}
        }
        if let Some(job) = start {
            review.running = interface_host::start(&ctx, engine, self.project_path.clone(), job);
        }
        if !close {
            self.interface.review = Some(review);
        } else if let ReviewKind::Assembly {
            link,
            reviewed_stamp: Some(stamp),
            ..
        } = review.kind
        {
            self.interface.watch.acknowledge_link(link, stamp);
        }
        if recompute {
            match self.interface.review.as_ref().map(|r| &r.kind) {
                Some(ReviewKind::Publish { .. }) => self.preview_publish(&ctx, engine),
                Some(ReviewKind::Assembly { link, .. }) => {
                    let link_id = *link;
                    self.open_assembly_link(&ctx, engine, link_id);
                }
                None => {}
            }
        }
        if choose {
            let proposed = design.clone();
            self.start_pick(&ctx, Pick::Design, proposed.as_deref());
        }
        CardResponse::output(None)
    }
}

/// The preview's text for Copy report.
/// Each item both the board and the linked design changed: what each side
/// did, and which side wins (`choices`, one per conflict).
fn conflict_choices(ui: &mut Ui, conflicts: &[Conflict], choices: &mut [Option<Side>]) {
    for (n, (conflict, choice)) in conflicts.iter().zip(choices.iter_mut()).enumerate() {
        ui.push_id(("conflict", n), |ui| {
            kit::value_row(ui, &conflict.name, &conflict.board);
            kit::value_row(ui, "", &conflict.linked_design);
            kit::choice_row(
                ui,
                "Wins",
                choice,
                &[
                    (Some(Side::Board), "The board".to_owned()),
                    (Some(Side::LinkedDesign), "The linked design".to_owned()),
                ],
            );
        });
    }
}

/// The side chosen for each conflict, for `assembly.update`'s `resolve`.
pub(super) fn resolutions(conflicts: &[Conflict], choices: &[Option<Side>]) -> Vec<Resolution> {
    conflicts
        .iter()
        .zip(choices)
        .filter_map(|(c, wins)| {
            wins.map(|wins| Resolution {
                item: c.item.clone(),
                wins,
            })
        })
        .collect()
}

fn report(review: &Review) -> String {
    match &review.kind {
        ReviewKind::Publish {
            preview: Some(p), ..
        } => {
            let mut lines = vec![publish_summary(p)];
            lines.extend(publish_blockers(p).into_iter().map(|b| b.title));
            for g in publish_groups(p) {
                lines.push(g.title);
                lines.extend(g.lines.into_iter().map(|l| format!("  {l}")));
            }
            lines.join("\n")
        }
        ReviewKind::Assembly {
            preview: Some(p),
            choices,
            ..
        } => {
            let (summary, blockers, groups) = assembly_content(p, choices);
            let mut lines = vec![summary];
            lines.extend(blockers.into_iter().map(|b| b.title));
            for g in groups {
                lines.push(g.title);
                lines.extend(g.lines.into_iter().map(|l| format!("  {l}")));
            }
            lines.join("\n")
        }
        _ => String::new(),
    }
}

/// The preview while its request runs, or after it failed: the review's
/// header and inputs, the status in the footer, the primary disabled.
#[allow(clippy::too_many_arguments, reason = "one docked panel's whole state")]
fn waiting_panel(
    ui: &mut Ui,
    title: &str,
    primary: &str,
    status: &str,
    refusal: Option<&str>,
    opening: bool,
    retry: &mut bool,
    inputs: impl FnOnce(&mut Ui),
) -> Option<DialogAction> {
    let failed = refusal.is_some();
    let panel = DialogPanel {
        kind: "Review",
        body_rows: f32::INFINITY,
        primary_disabled: Some(status),
        refusal,
        reset_scroll: opening,
        status: Some(status),
        ..DialogPanel::new(review_id(), "export", title, primary)
    };
    panel.show(ui, |ui| {
        if failed {
            *retry = kit::summary_row(ui, status, Some("Try again"));
        } else {
            kit::status(ui, status, kit::Tone::Dim);
        }
        inputs(ui);
    })
}

#[cfg(test)]
mod empty_board_interface_tests {
    use super::*;

    #[test]
    fn empty_board_shows_automatic_datum_summary_without_noisy_board_group_or_badge()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let (engine, _) = crate::file_ui::new_project()?;
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut editor = PcbEditor::default();
        let out = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(300.0, 900.0),
                )),
                ..Default::default()
            },
            |ui| {
                editor.interface_section(ui, &engine);
            },
        );
        let texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t == "INTERFACE"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "7 automatic"), "{texts:?}");
        assert!(
            !texts.iter().any(|t| t == "7"),
            "Interface badge must not count automatic datums: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == "BOARD"),
            "Redundant single nested BOARD group must be dropped on empty board: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "AUTOMATIC"), "{texts:?}");
        Ok(())
    }

    #[test]
    fn f5_linked_reroute_plans_atomic_batch_and_undoes_in_single_step()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        // Pick a real two-pad net on the demo board so autoroute planning produces
        // non-empty copper edits to commit atomically.
        let pads = sparksmith_core::layout::pads(engine.project());
        let mut counts = std::collections::BTreeMap::<Id, usize>::new();
        for pad in &pads {
            *counts.entry(pad.net).or_default() += 1;
        }
        let net = counts
            .into_iter()
            .find_map(|(id, n)| (n >= 2).then_some(id))
            .ok_or("demo board net with at least 2 pads")?;
        let base_rev = engine.revision();
        let expected_rev = base_rev + 1;

        let ctx = egui::Context::default();
        let mut editor = PcbEditor::default();
        editor.interface.pending_reroute = Some(PendingReroute {
            link_id: AssemblyLinkId(1),
            expected_link_hash: None,
            base_revision: base_rev,
            expected_revision: expected_rev,
            affected_nets: vec![net],
            refill_stale: false,
            phase: PendingReroutePhase::WaitingForUpdate { wait_frames: 0 },
        });

        // Simulate the linked update landing and advancing revision by exactly 1.
        engine.apply(
            base_rev,
            Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::RenameProject {
                    name: "After linked update".into(),
                },
            ),
        )?;
        assert_eq!(engine.revision(), expected_rev);

        // interface_poll must NOT emit individual routing ops; it plans off-thread
        // and delivers one atomic PendingRerouteBatch.
        let mut batch = None;
        for _ in 0..200 {
            let single = editor.interface_poll(&ctx, &engine);
            assert!(
                single.is_none(),
                "linked reroute must not emit individual per-frame operations"
            );
            if let Some(ready) = editor.take_reroute_batch() {
                batch = Some(ready);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let batch = batch.ok_or("expected atomic reroute batch")?;
        assert_eq!(batch.expected_revision, expected_rev);
        assert!(!batch.ops.is_empty());
        assert!(batch.report.is_some());

        // Applying the batch commits in ONE single revision / undo step.
        let tracks_before = engine.project().tracks.clone();
        let applied = apply_reroute_batch(&mut engine, batch.expected_revision, batch.ops)?;
        assert!(applied);
        assert_eq!(engine.revision(), expected_rev + 1);

        // Single undo reverts the entire routing batch cleanly.
        engine.undo()?;
        assert_eq!(engine.project().tracks, tracks_before);
        Ok(())
    }

    #[test]
    fn f5_linked_reroute_discards_stale_or_unconfirmed_update()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let net = engine
            .project()
            .nets
            .first()
            .map(|n| n.id)
            .ok_or("demo board net")?;
        let base_rev = engine.revision();
        let ctx = egui::Context::default();

        // 1. Intervening edit pushes revision past expected_revision: must discard without batch.
        let mut editor = PcbEditor::default();
        editor.interface.pending_reroute = Some(PendingReroute {
            link_id: AssemblyLinkId(1),
            expected_link_hash: None,
            base_revision: base_rev,
            expected_revision: base_rev + 1,
            affected_nets: vec![net],
            refill_stale: false,
            phase: PendingReroutePhase::WaitingForUpdate { wait_frames: 0 },
        });
        for name in ["Edit 1", "Edit 2"] {
            let rev = engine.revision();
            engine.apply(
                rev,
                Operation::Schematic(
                    sparksmith_core::schematic::SchematicCommand::RenameProject {
                        name: name.into(),
                    },
                ),
            )?;
        }
        assert!(editor.interface_poll(&ctx, &engine).is_none());
        assert!(editor.interface.pending_reroute.is_none());
        assert!(editor.take_reroute_batch().is_none());

        // 2. Unconfirmed linked update (expected link hash absent): must discard without batch.
        let rev2 = engine.revision();
        editor.interface.pending_reroute = Some(PendingReroute {
            link_id: AssemblyLinkId(42),
            expected_link_hash: Some(sparksmith_core::ContentHash([0xAB; 32])),
            base_revision: rev2,
            expected_revision: rev2 + 1,
            affected_nets: vec![net],
            refill_stale: false,
            phase: PendingReroutePhase::WaitingForUpdate { wait_frames: 0 },
        });
        engine.apply(
            rev2,
            Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::RenameProject {
                    name: "Unrelated edit".into(),
                },
            ),
        )?;
        assert!(editor.interface_poll(&ctx, &engine).is_none());
        assert!(editor.interface.pending_reroute.is_none());
        assert!(editor.take_reroute_batch().is_none());
        Ok(())
    }
}
