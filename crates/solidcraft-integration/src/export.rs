//! The board's exact export (slice A5 of docs/architecture/
//! board-plan-and-interface.md): the tiers, progress and cancel, and the
//! per-export geometry-fit check.
//!
//! **Tiers** ([`Tier`]). The *interface* is the slots alone and is only
//! published (`interface.publish`, [`crate::interface`]). *Mechanical*, the
//! default, is the laminate, the pads and the parts; *full* adds every
//! copper body (tracks, vias and fills). [`section`] is the board each tier
//! builds, for a publish's section 2 and for [`board`] alike.
//!
//! **Progress and cancel** ([`Watch`]). A build counts each Solidcraft
//! command on its watch and says which stage it is in; another thread reads
//! [`Watch::progress`] and may [`Watch::cancel`]. A cancelled export stops
//! at its next command or checked body ([`Error::Cancelled`]) and writes
//! nothing: one command (the board's evaluation, the save) runs to its end
//! first, and a save that ends after the cancel is removed.
//!
//! **The geometry-fit check** ([`check`], slice G1). After every
//! mechanical or full build, before anything is written, the built flat
//! bodies are compared with the board plan they were built from
//! ([`plan::check`]): each planned body built once, of its kind, source and
//! layer; its top and bottom faces, read from the exact model, on the
//! plan's loops (the area between them exact, every point within
//! [`plan::PARITY_MM`]), with the plan's holes and between the plan's
//! heights; and no flat body built that the plan lacks. Laminate slabs are
//! checked by outline like copper; a copper body's volume is one more sign
//! (within [`plan::PARITY_VOLUME`]). A model that does not fit is refused
//! by default ([`Error::Unfit`], naming every body that differs in the
//! user's words, [`Report::lines`]) and nothing is written; asked to
//! ([`Unfit::Write`]), the export writes it all the same and its report
//! says where it is wrong.
use crate::project::{self, NativeModel, plan};
use crate::{Error, Result};
use serde::Serialize;
use sparksmith_core::model::Project;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

pub use crate::native::{
    COMPONENT_METADATA_KEY, DEFAULT_EXTENSION, LEGACY_EXTENSION, WireHarnessScCreated,
    WireHarnessScSpec, add_wire_harnesses_to_doc, export_wire_harness_sc,
};
pub use crate::project::plan::{Check, Difference, Problem, Source};
pub use crate::project_preview::{
    AssemblyFlexBend, AssemblyGlbBoard, AssemblyGlbMeshPart, AssemblyGlbScene, export_assembly_glb,
};
pub use sparksmith_core::model::interface::Tier;

/// Differences a report keeps whole; the rest are counted.
pub const MAX_REPORTED: usize = 200;

/// Differing bodies a refusal's message names; the rest are counted.
pub const NAMED_IN_REFUSAL: usize = 5;

/// The file an export writes. The model is the same exact build, checked
/// against the board plan the same way, whatever the format.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// The native, parametric `.sc` SolidCraft design.
    #[default]
    Solidcraft,
    /// A STEP (ISO 10303-21) assembly written by Solidcraft's exporter:
    /// the board's bodies and each part as a component. Exchange only:
    /// it keeps no parameters.
    Step,
    /// A binary glTF (`.glb`) of the same bodies' meshes, for viewers and
    /// renderers. Exchange only.
    Glb,
}

impl Format {
    /// The extension of the file the format writes, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Solidcraft => crate::native::DEFAULT_EXTENSION,
            Self::Step => "step",
            Self::Glb => "glb",
        }
    }

    /// How the format reads in the window.
    pub fn label(self) -> &'static str {
        match self {
            Self::Solidcraft => "SolidCraft",
            Self::Step => "STEP",
            Self::Glb => "GLB",
        }
    }
}

/// What an export does with a model that does not fit the board plan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Unfit {
    /// Write nothing; the export fails with [`Error::Unfit`].
    #[default]
    Refuse,
    /// Write it all the same; the report lists every body that differs.
    Write,
}

/// Where an export is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Not started.
    Waiting,
    /// Issuing the model's commands.
    Building,
    /// Evaluating the board's design (one command; it cannot stop inside).
    Evaluating,
    /// Comparing the built bodies with the board plan.
    Checking,
    /// Writing the file (one command; it cannot stop inside).
    Saving,
    /// Finished, or stopped.
    Done,
}

impl Stage {
    const ALL: [Self; 6] = [
        Self::Waiting,
        Self::Building,
        Self::Evaluating,
        Self::Checking,
        Self::Saving,
        Self::Done,
    ];

    fn index(self) -> u8 {
        match self {
            Self::Waiting => 0,
            Self::Building => 1,
            Self::Evaluating => 2,
            Self::Checking => 3,
            Self::Saving => 4,
            Self::Done => 5,
        }
    }

    fn of(index: u8) -> Self {
        Self::ALL
            .get(usize::from(index))
            .copied()
            .unwrap_or(Self::Done)
    }
}

/// An export's progress and cancel, shared between the thread that builds
/// and the one that shows it.
#[derive(Debug, Default)]
pub struct Watch {
    cancelled: AtomicBool,
    stage: AtomicU8,
    commands: AtomicU64,
    checked: AtomicU64,
    to_check: AtomicU64,
}

/// What [`Watch::progress`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub stage: Stage,
    /// Solidcraft commands run so far.
    pub commands: u64,
    /// Bodies compared with the plan, of `to_check`.
    pub checked: u64,
    pub to_check: u64,
    pub cancelled: bool,
}

impl Progress {
    /// The progress as the user reads it.
    pub fn text(&self) -> String {
        let doing = match self.stage {
            Stage::Waiting => "Starting".to_owned(),
            Stage::Building => format!("Building the model · {} commands", self.commands),
            Stage::Evaluating => "Evaluating the board".to_owned(),
            Stage::Checking => format!(
                "Checking bodies against the board · {} of {}",
                self.checked, self.to_check
            ),
            Stage::Saving => "Writing the file".to_owned(),
            Stage::Done => "Finished".to_owned(),
        };
        if self.cancelled && self.stage != Stage::Done {
            format!("{doing} · stopping")
        } else {
            doing
        }
    }
}

impl Watch {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Stop the export at its next command or checked body.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub fn progress(&self) -> Progress {
        Progress {
            stage: Stage::of(self.stage.load(Ordering::Relaxed)),
            commands: self.commands.load(Ordering::Relaxed),
            checked: self.checked.load(Ordering::Relaxed),
            to_check: self.to_check.load(Ordering::Relaxed),
            cancelled: self.is_cancelled(),
        }
    }

    fn stopped(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Before each Solidcraft command ([`crate::native::Native`]).
    pub(crate) fn command(&self) -> Result<()> {
        self.stopped()?;
        self.commands.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Enter `stage`; refused once cancelled.
    pub(crate) fn enter(&self, stage: Stage) -> Result<()> {
        self.stopped()?;
        self.stage.store(stage.index(), Ordering::Relaxed);
        Ok(())
    }

    fn finish(&self) {
        self.stage.store(Stage::Done.index(), Ordering::Relaxed);
    }
}

/// The board a tier builds after its slots: none for the interface; the
/// board without tracks, vias and fills for the mechanical tier; all of it
/// for the full tier.
pub fn section(project: &Project, tier: Tier) -> Option<Project> {
    match tier {
        Tier::Interface => None,
        Tier::Full => Some(project.clone()),
        Tier::Mechanical => {
            let mut board = project.clone();
            board.tracks = Default::default();
            board.vias = Default::default();
            board.fills = Default::default();
            Some(board)
        }
    }
}

/// Check `model`, built from `board`, against `board`'s plan, counting on
/// `watch` and stopping when it is cancelled.
pub fn check(board: &Project, model: &NativeModel, watch: &Watch) -> Result<Check> {
    watch.enter(Stage::Checking)?;
    check_against(&plan::of(board)?, model, watch)
}

/// Check `model` against `plan`, counting on `watch`.
fn check_against(plan: &plan::BoardPlan, model: &NativeModel, watch: &Watch) -> Result<Check> {
    let to_check = model
        .native_geometry()?
        .iter()
        .filter(|g| plan::is_flat(g.kind))
        .count();
    watch.to_check.store(
        u64::try_from(to_check).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    watch.checked.store(0, Ordering::Relaxed);
    let mut step = || {
        watch.stopped()?;
        watch.checked.fetch_add(1, Ordering::Relaxed);
        Ok(())
    };
    plan::check(plan, model, &mut step)
}

/// What an export wrote and found.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub tier: Tier,
    /// Bodies in the written design (the board's; an interface's
    /// reference bodies not counted).
    pub bodies: usize,
    /// The geometry-fit check; `None` for the interface tier, which
    /// builds no board.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<Check>,
    /// Differences past [`MAX_REPORTED`], left out of `check`.
    #[serde(skip_serializing_if = "is_zero")]
    pub more_differences: usize,
    /// Milliseconds spent building, checking and saving (`None` where the
    /// platform has no clock).
    pub ms: Timings,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Clone, Copy, Debug, Default, Serialize, schemars::JsonSchema)]
pub struct Timings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save: Option<f64>,
}

impl Report {
    /// Whether any built body differs from the plan.
    pub fn differs(&self) -> bool {
        self.more_differences > 0
            || self
                .check
                .as_ref()
                .is_some_and(|c| !c.differences.is_empty())
    }

    /// How many bodies differ from the plan.
    pub fn difference_count(&self) -> usize {
        self.check
            .as_ref()
            .map_or(0, |c| c.differences.len())
            .saturating_add(self.more_differences)
    }

    /// Each differing body in the user's words, naming its object as the
    /// document does ("Track 12 on the top layer: built, but not as
    /// planned").
    pub fn lines(&self, project: &Project) -> Vec<String> {
        self.check
            .iter()
            .flat_map(|c| &c.differences)
            .map(|d| describe(project, d))
            .collect()
    }
}

/// The message of an export refused because `report`'s bodies do not
/// fit `project`'s board: how many, the first few named.
pub fn refusal(project: &Project, report: &Report) -> String {
    let count = report.difference_count();
    let mut named: Vec<String> = report
        .lines(project)
        .into_iter()
        .take(NAMED_IN_REFUSAL)
        .collect();
    if count > named.len() {
        named.push(format!("and {} more", count - named.len()));
    }
    format!(
        "export.unfit: {count} {} the board, so nothing was written: {}. \
         Export again with write_anyway to write the model all the same",
        if count == 1 {
            "body of the model does not fit"
        } else {
            "bodies of the model do not fit"
        },
        named.join("; ")
    )
}

/// How a built body misses its plan body, in the user's words: its
/// holes, its outline, its heights and its volume, each only where it
/// differs.
fn misfit(fit: &plan::Fit) -> String {
    let mut parts = Vec::new();
    if !fit.holes_fit() {
        let [top, bottom] = fit.built_holes;
        let built = if top == bottom {
            format!("{top}")
        } else {
            format!("{top} on top and {bottom} below")
        };
        parts.push(format!(
            "it has {built} {} where the board has {}",
            if top == 1 && bottom == 1 {
                "hole"
            } else {
                "holes"
            },
            fit.planned_holes
        ));
    }
    if !fit.outline_fits() {
        let off = if fit.deviation_mm >= project::fit::SEARCH_MM {
            format!("{:.0} mm or more", project::fit::SEARCH_MM)
        } else {
            format!("{:.4} mm", fit.deviation_mm)
        };
        parts.push(format!(
            "its outline is off by up to {off} ({:.4} mm² differs)",
            fit.area_mm2
        ));
    }
    if !fit.heights_fit() {
        let [low, high] = fit.built_z;
        let [plow, phigh] = fit.planned_z;
        parts.push(format!(
            "it is {:.4} mm thick from z {low:.4} mm where the board has {:.4} mm from z {plow:.4} mm",
            high - low,
            phigh - plow
        ));
    }
    if !fit.volume_fits()
        && let Some(change) = fit.volume_change
    {
        parts.push(format!("its volume is {:+.3} %", change * 100.0));
    }
    parts.join(", ")
}

/// One difference in the user's words.
pub fn describe(project: &Project, difference: &Difference) -> String {
    let object = match difference.source {
        Source::Board => format!(
            "The laminate from z {:.3} to {:.3} mm",
            difference.measure.min[2], difference.measure.max[2]
        ),
        Source::Pad { instance, pad } => match project.instance(instance) {
            Some(i) => format!("Pad {pad} of {}", i.designator),
            None => format!("Pad {pad} of part {instance}"),
        },
        Source::Bridge {
            instance,
            group,
            bridge,
        } => {
            let owner = project
                .instance(instance)
                .map_or_else(|| format!("part {instance}"), |i| i.designator.clone());
            format!("Bridge {bridge} of {owner} group {group}")
        }
        Source::Track { track } => format!("Track {track}"),
        Source::Via { via } => format!("Via {via}"),
        Source::Fill { fill } => format!("Fill {fill}"),
    };
    let layer = match difference.layer {
        Some(sparksmith_core::CopperLayer::Top) => " on the top layer".to_owned(),
        Some(sparksmith_core::CopperLayer::Bottom) => " on the bottom layer".to_owned(),
        Some(sparksmith_core::CopperLayer::Inner(n)) => format!(" on inner layer {n}"),
        None => String::new(),
    };
    let what = if matches!(difference.source, Source::Bridge { .. }) {
        "bridge copper"
    } else {
        kind_name(difference.kind)
    };
    let how = match (difference.problem, &difference.fit) {
        (Problem::PlannedNotBuilt, Some(fit)) => {
            format!("its {what} was built in another shape: {}", misfit(fit))
        }
        (Problem::PlannedNotBuilt, None) => format!("its {what} is missing from the model"),
        (Problem::BuiltNotPlanned, _) => format!("the model has a {what} the board does not"),
    };
    format!("{object}{layer}: {how}")
}

fn kind_name(kind: crate::material::BodyKind) -> &'static str {
    use crate::material::BodyKind as K;
    match kind {
        K::Substrate => "laminate slab",
        K::PadCopper => "pad copper",
        K::CopperTrack => "track copper",
        K::ViaCopper => "via copper",
        K::ViaFill => "via fill",
        K::FillCopper => "fill copper",
        _ => "body",
    }
}

#[cfg(not(target_arch = "wasm32"))]
type Clock = std::time::Instant;

#[cfg(not(target_arch = "wasm32"))]
fn clock() -> Option<Clock> {
    Some(std::time::Instant::now())
}

#[cfg(target_arch = "wasm32")]
type Clock = ();

#[cfg(target_arch = "wasm32")]
fn clock() -> Option<Clock> {
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn since(start: Option<Clock>) -> Option<f64> {
    start.map(|s| s.elapsed().as_secs_f64() * 1e3)
}

#[cfg(target_arch = "wasm32")]
fn since(_: Option<Clock>) -> Option<f64> {
    None
}

/// Export `project`'s board at `tier` to `output`: build the exact model,
/// check it against the board plan, then let the host stage and publish
/// the native file without replacing any destination. Refuses an existing
/// file before building, a board whose outline is invalid (the model would
/// be of an earlier outline), and the interface tier, which is published with
/// `interface.publish`. A model that does
/// not fit the plan is refused ([`Error::Unfit`], writing nothing) unless
/// `unfit` is [`Unfit::Write`]. Stops with [`Error::Cancelled`], writing
/// nothing, once `watch` is cancelled.
pub fn board(
    project: &Project,
    tier: Tier,
    output: crate::native::files::NewFile<'_>,
    watch: &Arc<Watch>,
    unfit: Unfit,
) -> Result<Report> {
    board_as(project, tier, Format::Solidcraft, output, watch, unfit)
}

/// [`board`] written as `format`: the same build and fit check, then the
/// native file, or a STEP or GLB file through Solidcraft's exporter
/// (Beta.2 QA: the board had no STEP or GLB export). The output's
/// extension must be the format's.
pub fn board_as(
    project: &Project,
    tier: Tier,
    format: Format,
    output: crate::native::files::NewFile<'_>,
    watch: &Arc<Watch>,
    unfit: Unfit,
) -> Result<Report> {
    let result = board_inner(project, tier, format, output, watch, unfit);
    watch.finish();
    result
}

fn board_inner(
    project: &Project,
    tier: Tier,
    format: Format,
    output: crate::native::files::NewFile<'_>,
    watch: &Arc<Watch>,
    unfit: Unfit,
) -> Result<Report> {
    let extension = format.extension();
    let named = match format {
        Format::Solidcraft => Path::new(output.path()).extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case(crate::native::DEFAULT_EXTENSION)
                || ext.eq_ignore_ascii_case(crate::native::LEGACY_EXTENSION)
        }),
        Format::Step | Format::Glb => Path::new(output.path())
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension)),
    };
    if output.path().len() > 4095 || !named {
        return Err(Error::Invalid(format!(
            "use a .{extension} path shorter than 4096 bytes"
        )));
    }
    if Path::new(output.path()).try_exists()? {
        return Err(Error::Invalid(format!(
            "output exists; choose a new .{extension} filename"
        )));
    }
    let board = section(project, tier).ok_or_else(|| {
        Error::Invalid(
            "export.tier: the interface tier is published with interface.publish; \
             export mechanical or full"
                .into(),
        )
    })?;
    if let Some(why) = project.board_shape.invalid() {
        return Err(Error::Invalid(format!(
            "export.outline_invalid: the board outline is not valid: {why} The export waits until \
             it is"
        )));
    }
    watch.enter(Stage::Building)?;
    let started = clock();
    let mut model = project::build_watched(&board, Arc::clone(watch))?;
    let build = since(started);
    watch.enter(Stage::Checking)?;
    let plan = plan::of(&board)?;
    write(
        &board,
        &plan,
        &mut model,
        (tier, format),
        output,
        watch,
        (build, unfit),
    )
}

/// Check `model` against `plan`, the plan of `board` (the board it was
/// built from), then save it whole to `output`, unless it does not fit and
/// `unfit` refuses it; the report says both.
fn write(
    board: &Project,
    plan: &plan::BoardPlan,
    model: &mut NativeModel,
    (tier, format): (Tier, Format),
    output: crate::native::files::NewFile<'_>,
    watch: &Watch,
    (build, unfit): (Option<f64>, Unfit),
) -> Result<Report> {
    let started = clock();
    let checked = check_against(plan, model, watch)?;
    let check_ms = since(started);
    check_fit(
        board,
        tier,
        &checked,
        unfit,
        Timings {
            build,
            check: check_ms,
            save: None,
        },
    )?;
    watch.enter(Stage::Saving)?;
    let started = clock();
    match format {
        Format::Solidcraft => save_whole(model, output, watch)?,
        Format::Step | Format::Glb => save_exchange(model, format, output, watch)?,
    }
    let save = since(started);
    let bodies = model.native_geometry()?.len();
    Ok(report(
        tier,
        bodies,
        Some(checked),
        Timings {
            build,
            check: check_ms,
            save,
        },
    ))
}

/// The one fit policy of every native delivery, the standalone export and
/// the board interface's publication alike: a model whose bodies differ
/// from the board plan is refused ([`Error::Unfit`], naming them) unless
/// `unfit` says to write it all the same.
pub fn check_fit(
    board: &Project,
    tier: Tier,
    checked: &Check,
    unfit: Unfit,
    ms: Timings,
) -> Result<()> {
    if checked.differences.is_empty() || unfit == Unfit::Write {
        return Ok(());
    }
    let report = report(tier, 0, Some(checked.clone()), ms);
    Err(Error::Unfit {
        message: refusal(board, &report),
        report: Box::new(report),
    })
}

/// A report of `check`, its differences past [`MAX_REPORTED`] counted.
pub fn report(tier: Tier, bodies: usize, check: Option<Check>, ms: Timings) -> Report {
    let mut more = 0;
    let check = check.map(|mut c| {
        more = c.differences.len().saturating_sub(MAX_REPORTED);
        c.differences.truncate(MAX_REPORTED);
        c
    });
    Report {
        tier,
        bodies,
        check,
        more_differences: more,
        ms,
    }
}

/// Have the host publish `model` only after serialization completes and
/// cancellation has been checked. The host owns staging and cleanup.
fn save_whole(
    model: &NativeModel,
    output: crate::native::files::NewFile<'_>,
    watch: &Watch,
) -> Result<()> {
    // Check cancellation after serialization and before the host publishes.
    let writer = |target: &str, write: &mut dyn FnMut(&str) -> Result<()>| {
        output.writer.write_new(target, &mut |staged| {
            write(staged)?;
            if watch.is_cancelled() {
                return Err(Error::Cancelled);
            }
            Ok(())
        })
    };
    model.save(crate::native::files::NewFile::new(output.path(), &writer))
}

/// Have the host publish `model` written as the exchange `format` by
/// Solidcraft's exporter, once it is written whole and the export was not
/// cancelled meanwhile. The host owns staging and cleanup.
fn save_exchange(
    model: &mut NativeModel,
    format: Format,
    output: crate::native::files::NewFile<'_>,
    watch: &Watch,
) -> Result<()> {
    output.writer.write_new(output.path(), &mut |staged| {
        model.export_exchange(staged, format.extension())?;
        if watch.is_cancelled() {
            return Err(Error::Cancelled);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests;
