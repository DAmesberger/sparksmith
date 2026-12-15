//! The 3D model pipeline: makes the board's and package previews' models
//! off the UI thread, keeps only results for the current input, and maps
//! picks back to electronics objects. Selection and highlight recolour
//! cached meshes; only a changed project or package preview rebuilds
//! geometry. The worker also packs the GPU vertices
//! ([`crate::model_scene`]), so the UI thread never walks a mesh.
//!
//! The board's model is the live view's ([`Flat::Meshed`]): its flat
//! bodies are meshed from the board plan, and each part is its package
//! revision's own design, placed by the document's transforms. The worker
//! keeps the last board model only, and makes every next board (an edit,
//! an undo, a redo, a refill) from what it kept
//! ([`sparksmith_solidcraft::project::update`]): no earlier model is kept
//! for an undo, and no native design of the board is made. The exact model
//! is built only to export. A board's instance marking decals are made there too
//! and appended to the drawn geometry (display only, never the native
//! model); the worker keeps their per-instance cache between builds, and
//! the read and checked library model files ([`SourceCache`]), so a board
//! rebuild never re-hashes or re-reads an unchanged STEP or glTF.
use crate::model_scene::{self, ModelScene};
use crate::viewport::Viewport;
use sparksmith_core::library::model3d::ModelDefinition;
use sparksmith_core::library::{Definition, ModelPlacement, PackageDefinition, PackageModel};
use sparksmith_core::{Engine, Id, Project};
use sparksmith_solidcraft::marking::board::BoardMarkings;
use sparksmith_solidcraft::models::imported::SourceCache;
use sparksmith_solidcraft::project::{Flat, Source};
use sparksmith_solidcraft::stack::Stack;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

/// Cache key identifying one exact board revision in a multi-board assembly.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoardCacheKey {
    pub board_slug: String,
    pub revision_hash: String,
}

/// Identifies a selectable 3D member inside the live Assembly Viewport.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AssemblyMemberRef {
    Board(String),
    Interconnect(String),
    Mechanical(String),
}

impl AssemblyMemberRef {
    /// Canonical Hub / glTF 2.0 node key (`pcb__<id>`, `ic__<id>`, `mech__<id>`).
    pub fn node_key(&self) -> String {
        match self {
            Self::Board(id) => format!("pcb__{id}"),
            Self::Interconnect(id) => format!("ic__{id}"),
            Self::Mechanical(id) => format!("mech__{id}"),
        }
    }
}

/// One child PCB participating in a live 3D multi-board assembly render.
#[derive(Clone, Debug)]
pub struct AssemblyBoardInput {
    pub id: String,
    pub board_slug: String,
    pub revision_hash: String,
    pub project: Arc<Project>,
    pub transform: sparksmith_core::geometry::Transform3,
    pub explode_axis: [f64; 3],
    pub explode_distance_mm: f64,
}

/// One linked mechanical shell participating in a live 3D assembly render.
#[derive(Clone, Debug)]
pub struct AssemblyMechanicalInput {
    pub id: String,
    pub transform: sparksmith_core::geometry::Transform3,
    pub default_opacity: f32,
    pub inner_bounds_mm: Option<([f64; 3], [f64; 3])>,
    pub explode_axis: [f64; 3],
    pub explode_distance_mm: f64,
    pub mesh: Option<Arc<sparksmith_solidcraft::geom::Mesh>>,
}

/// Display-only options for the live 3D Assembly Viewport (transform-only repack; zero board rebuild).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AssemblyDisplayOptions {
    pub explode_fraction: f32,
    pub mechanical_xray: bool,
    pub isolated_board: Option<String>,
}

/// Complete scene request for [`Job::Assembly`].
#[derive(Clone, Debug)]
pub struct AssemblySceneInput {
    pub fingerprint: u64,
    pub boards: Vec<AssemblyBoardInput>,
    pub interconnects: Vec<(String, sparksmith_assembly::AssemblyMeshPart)>,
    pub mechanicals: Vec<AssemblyMechanicalInput>,
    pub display: AssemblyDisplayOptions,
}

/// Diagnostics from the last multi-board assembly build on the worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AssemblyBuildStats {
    pub boards_rebuilt: usize,
    pub boards_reused: usize,
    pub transform_only_repack: bool,
}

/// What a model was built from. Projects compare by shared identity, so a
/// draft-only edit never rebuilds the board model.
#[derive(Clone, Debug)]
pub enum ModelKey {
    Project(Arc<Project>),
    /// A package envelope preview, keyed by its content.
    Package(Vec<u8>),
    /// A live multi-board 3D assembly snapshot, keyed by its deterministic fingerprint.
    Assembly(u64),
}

impl PartialEq for ModelKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Project(a), Self::Project(b)) => Arc::ptr_eq(a, b),
            (Self::Package(a), Self::Package(b)) => a == b,
            (Self::Assembly(a), Self::Assembly(b)) => a == b,
            _ => false,
        }
    }
}

impl ModelKey {
    pub fn package(package: &PackageDefinition) -> Option<Self> {
        serde_json::to_vec(package).ok().map(Self::Package)
    }

    fn kind_slot(&self) -> usize {
        match self {
            Self::Project(_) => 0,
            Self::Package(_) => 1,
            Self::Assembly(_) => 2,
        }
    }
}

/// A package's library model as its preview builds it: the definition (a
/// published revision or the open draft's pending one) and its packed
/// asset bytes.
#[derive(Clone)]
pub struct LibraryAsset {
    pub model: ModelDefinition,
    pub bytes: sparksmith_core::library::bundle::AssetBytes,
}

/// The library model `package` uses, resolved in `engine`'s published
/// library or, for a model draft just imported, its pending revision.
/// `Err` names what is missing; `Ok(None)` for a package without one.
pub fn library_asset(
    engine: &Engine,
    package: &PackageDefinition,
) -> Result<Option<LibraryAsset>, String> {
    let model_ref = match &package.model {
        PackageModel::Library(use_) => use_.model,
        // A part file is a Model of format `solidcraft` (docs/part-files.md).
        PackageModel::PartFile(part) => part.model,
        _ => return Ok(None),
    };
    let library = &engine.project().library;
    let model = match library.model(model_ref) {
        Some(published) => published.definition.clone(),
        None => engine
            .drafts()
            .get(model_ref.id)
            .filter(|d| d.pending() == Some(model_ref.revision))
            .and_then(|d| match &d.definition {
                Definition::Model(model) => Some(model.as_ref().clone()),
                _ => None,
            })
            .ok_or_else(|| format!("The model {model_ref} is not in the library"))?,
    };
    let bytes = library
        .assets
        .iter()
        .find(|a| a.hash == model.asset.hash)
        .map(|a| a.data.clone())
        .ok_or_else(|| format!("The model file {} is not packed", model.asset.file_name))?;
    Ok(Some(LibraryAsset { model, bytes }))
}

enum Job {
    /// A board, with the flag that stops its build once a newer request
    /// replaces it.
    Project(u64, Arc<Project>, Arc<AtomicBool>),
    Package(u64, Box<PackageDefinition>, Option<Box<LibraryAsset>>),
    /// A live multi-board 3D assembly, reusing per-board `KeptBoard` caches.
    Assembly(u64, Box<AssemblySceneInput>, Arc<AtomicBool>),
    /// A build that panics, as a dependency's bug would.
    #[cfg(test)]
    Panic(u64),
}

impl Job {
    fn ticket(&self) -> u64 {
        match self {
            Self::Project(ticket, ..) | Self::Package(ticket, ..) | Self::Assembly(ticket, ..) => {
                *ticket
            }
            #[cfg(test)]
            Self::Panic(ticket) => *ticket,
        }
    }
}

/// A built job's display geometry, pick sources and board stack.
type BuiltGeometry = Result<
    (
        Vec<sparksmith_solidcraft::scene::Geometry>,
        Vec<Source>,
        Stack,
    ),
    String,
>;

type BoardModel = sparksmith_solidcraft::project::NativeModel;

/// Per-board cached native model and packed GPU cache for live multi-board assemblies,
/// keyed by `(board_slug, board_revision_hash)` so transform-only updates (gizmo drag,
/// explode slider, X-Ray, isolate) rebuild ZERO board geometry.
pub(crate) struct KeptBoard {
    pub(crate) model: BoardModel,
    pub(crate) decals: Vec<sparksmith_solidcraft::scene::Geometry>,
    #[allow(dead_code)]
    pub(crate) stack: Stack,
    pub(crate) packed: model_scene::PackedMeshCache,
}

/// What the worker keeps between builds.
#[derive(Default)]
struct Kept {
    /// The last board model and the board it was made from, for the next
    /// board (an edit, an undo or a redo alike) to be made from.
    board: Option<(Arc<Project>, BoardModel)>,
    markings: BoardMarkings,
    sources: SourceCache,
    /// Persistent GPU-ready mesh, chunk, and instance buffer cache reused
    /// across edits so unchanged bodies keep stable `InstancedMesh::key`s.
    packed: model_scene::PackedMeshCache,
    /// Per-board native model + mesh cache for `Job::Assembly`, keyed by
    /// `(board_slug, board_revision_hash)`.
    assembly_boards: std::collections::HashMap<BoardCacheKey, KeptBoard>,
    /// Shared GPU mesh/instance buffer cache across composed assembly frames.
    assembly_packed: model_scene::PackedMeshCache,
}

/// How the worker made a board model, for `SPARKSMITH_TIMINGS`.
enum Made {
    /// The last model, updated or built anew (and why).
    Updated(sparksmith_solidcraft::project::Rebuilt),
    /// Built: the worker kept no board model.
    Built,
}

impl Made {
    /// With `SPARKSMITH_TIMINGS` set, print how board request `ticket` was
    /// made, why an update fell back to a build, and how long it took.
    fn report<T, E: std::fmt::Display>(&self, ticket: u64, took: Duration, made: &Result<T, E>) {
        if std::env::var_os("SPARKSMITH_TIMINGS").is_none() {
            return;
        }
        use sparksmith_solidcraft::project::Rebuilt;
        let how = match (self, made) {
            (_, Err(error)) => format!("failed: {error}"),
            (Self::Updated(Rebuilt::InPlace), _) => "updated from the last model".to_owned(),
            (Self::Updated(Rebuilt::Anew(Some(why))), _) => format!("built anew: {why}"),
            (Self::Updated(Rebuilt::Anew(None)) | Self::Built, _) => "built".to_owned(),
        };
        eprintln!(
            "sparksmith: board model {ticket} {how} in {:.2} s",
            took.as_secs_f64()
        );
    }
}

/// Build one job's display geometry and pick sources.
fn build(job: Job, kept: &mut Kept) -> (u64, BuiltGeometry) {
    match job {
        Job::Project(ticket, project, cancel) => {
            let started = std::time::Instant::now();
            let (made, how) = match kept.board.take() {
                Some((_, previous)) => match sparksmith_solidcraft::project::update(
                    previous,
                    &project,
                    &kept.sources,
                    Some(cancel),
                ) {
                    Ok((model, how)) => (Ok(model), Made::Updated(how)),
                    Err(error) => (Err(error), Made::Built),
                },
                None => (
                    sparksmith_solidcraft::project::build_flat(
                        &project,
                        &kept.sources,
                        Some(cancel),
                        Flat::Meshed,
                    ),
                    Made::Built,
                ),
            };
            how.report(ticket, started.elapsed(), &made);
            let built = made.and_then(|model| {
                // The drawn geometry shares the meshes; the model stays
                // for the next edit to update, without the decals.
                let mut geometry = model.geometry.clone();
                geometry.extend(
                    kept.markings
                        .decals(&project, &model.geometry, &model.sources),
                );
                for (instance, why) in kept.markings.failures() {
                    eprintln!("sparksmith: instance {instance} shows no marking: {why}");
                }
                let sources = model.sources.clone();
                let stack = Stack::of(&project.stackup, project.fabrication.pad_finish)?;
                kept.board = Some((Arc::clone(&project), model));
                Ok((geometry, sources, stack))
            });
            (ticket, built.map_err(|e| e.to_string()))
        }
        Job::Package(ticket, package, library) => {
            let built = match (&package.model, library) {
                (PackageModel::Library(use_), Some(asset)) => {
                    sparksmith_solidcraft::models::imported::preview(
                        &asset.model,
                        use_,
                        &asset.bytes,
                        &ModelPlacement::default(),
                    )
                    .and_then(|geometry| Ok((geometry, Vec::new(), Stack::none()?)))
                }
                (PackageModel::PartFile(_), Some(asset)) => {
                    sparksmith_solidcraft::project::preview_part(&package, &asset.bytes)
                        .and_then(|model| Ok((model.geometry, model.sources, Stack::none()?)))
                }
                _ => sparksmith_solidcraft::project::preview(&package)
                    .and_then(|model| Ok((model.geometry, model.sources, Stack::none()?))),
            };
            (ticket, built.map_err(|e| e.to_string()))
        }
        Job::Assembly(ticket, ..) => {
            // Handled directly by `build_assembly` in the worker loop.
            (
                ticket,
                Err("assembly jobs build via build_assembly".to_owned()),
            )
        }
        #[cfg(test)]
        Job::Panic(_) => std::panic::resume_unwind(Box::new("a build panicked")),
    }
}

type BuiltAssembly = (
    ModelScene,
    Vec<(u64, AssemblyMemberRef)>,
    AssemblyBuildStats,
);

/// Build or transform-only repack a live multi-board 3D assembly using `kept.assembly_boards`.
fn build_assembly(
    input: &AssemblySceneInput,
    cancel: Option<Arc<AtomicBool>>,
    kept: &mut Kept,
) -> Result<BuiltAssembly, String> {
    let mut stats = AssemblyBuildStats::default();
    let mut active_keys: Vec<BoardCacheKey> = Vec::with_capacity(input.boards.len());

    // 1. Ensure each board revision is present in `kept.assembly_boards` (cache hit skips build_flat).
    for board in &input.boards {
        let key = BoardCacheKey {
            board_slug: board.board_slug.clone(),
            revision_hash: board.revision_hash.clone(),
        };
        if kept.assembly_boards.contains_key(&key) {
            stats.boards_reused += 1;
        } else {
            let model = sparksmith_solidcraft::project::build_flat(
                &board.project,
                &kept.sources,
                cancel.clone(),
                Flat::Meshed,
            )
            .map_err(|e| format!("Board '{}' 3D build failed: {e}", board.id))?;
            let decals = kept
                .markings
                .decals(&board.project, &model.geometry, &model.sources);
            let stack = Stack::of(&board.project.stackup, board.project.fabrication.pad_finish)
                .map_err(|e| format!("Board '{}' stackup error: {e}", board.id))?;
            kept.assembly_boards.insert(
                key.clone(),
                KeptBoard {
                    model,
                    decals,
                    stack,
                    packed: model_scene::PackedMeshCache::default(),
                },
            );
            stats.boards_rebuilt += 1;
        }
        active_keys.push(key);
    }

    // Retain only active revisions plus up to 8 recent entries to keep memory bounded.
    if kept.assembly_boards.len() > active_keys.len().saturating_add(8) {
        let active_set: std::collections::HashSet<&BoardCacheKey> = active_keys.iter().collect();
        kept.assembly_boards.retain(|k, _| active_set.contains(k));
    }
    stats.transform_only_repack = stats.boards_rebuilt == 0 && stats.boards_reused > 0;

    let explode = f64::from(input.display.explode_fraction.clamp(0.0, 1.0));
    let mut pick_map: Vec<(u64, AssemblyMemberRef)> = Vec::new();
    let mut next_pick: u64 = 10_000;

    // Combine cached board geometry + decals per board without cloning underlying `Arc<Mesh>` data.
    let mut per_board_geoms: Vec<(
        Vec<sparksmith_solidcraft::scene::Geometry>,
        sparksmith_solidcraft::scene::Place,
        u64,
        bool,
    )> = Vec::with_capacity(input.boards.len());
    for (board, key) in input.boards.iter().zip(&active_keys) {
        let Some(cached) = kept.assembly_boards.get(key) else {
            continue;
        };
        let pick_id = next_pick;
        next_pick = next_pick.saturating_add(1);
        pick_map.push((pick_id, AssemblyMemberRef::Board(board.id.clone())));

        let explode_offset = [
            board.explode_axis[0] * board.explode_distance_mm * explode,
            board.explode_axis[1] * board.explode_distance_mm * explode,
            board.explode_axis[2] * board.explode_distance_mm * explode,
        ];
        let place = model_scene::transform3_to_place(&board.transform, explode_offset);
        let dimmed = input
            .display
            .isolated_board
            .as_deref()
            .is_some_and(|iso| iso != board.id);
        let mut combined = Vec::with_capacity(cached.model.geometry.len() + cached.decals.len());
        combined.extend(cached.model.geometry.iter().cloned());
        combined.extend(cached.decals.iter().cloned());
        per_board_geoms.push((combined, place, pick_id, dimmed));
    }

    let board_slices: Vec<model_scene::AssemblyBoardSlice<'_>> = per_board_geoms
        .iter()
        .map(
            |(geom, place, pick_id, dimmed)| model_scene::AssemblyBoardSlice {
                geometry: geom.as_slice(),
                place: *place,
                pick_id: *pick_id,
                dimmed: *dimmed,
            },
        )
        .collect();

    // Interconnects
    let mut ic_slices: Vec<model_scene::AssemblyInterconnectSlice<'_>> =
        Vec::with_capacity(input.interconnects.len());
    let mut ic_pick_by_id: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
    for (ic_id, part) in &input.interconnects {
        let pick_id = *ic_pick_by_id.entry(ic_id.as_str()).or_insert_with(|| {
            let p = next_pick;
            next_pick = next_pick.saturating_add(1);
            pick_map.push((p, AssemblyMemberRef::Interconnect(ic_id.clone())));
            p
        });
        ic_slices.push(model_scene::AssemblyInterconnectSlice {
            part,
            pick_id,
            place: None,
        });
    }

    // Linked mechanical shells (explicit mesh or synthesized shell box from `inner_bounds_mm`)
    let mut mech_meshes: Vec<(
        Arc<sparksmith_solidcraft::geom::Mesh>,
        sparksmith_solidcraft::scene::Place,
        u64,
        f32,
    )> = Vec::with_capacity(input.mechanicals.len());
    for mech in &input.mechanicals {
        let mesh = if let Some(explicit) = &mech.mesh {
            Arc::clone(explicit)
        } else if let Some((lo, hi)) = mech.inner_bounds_mm {
            model_scene::build_box_mesh(lo, hi)
        } else {
            continue;
        };
        let pick_id = next_pick;
        next_pick = next_pick.saturating_add(1);
        pick_map.push((pick_id, AssemblyMemberRef::Mechanical(mech.id.clone())));
        let explode_offset = [
            mech.explode_axis[0] * mech.explode_distance_mm * explode,
            mech.explode_axis[1] * mech.explode_distance_mm * explode,
            mech.explode_axis[2] * mech.explode_distance_mm * explode,
        ];
        let place = model_scene::transform3_to_place(&mech.transform, explode_offset);
        mech_meshes.push((mesh, place, pick_id, mech.default_opacity));
    }
    let mech_slices: Vec<model_scene::AssemblyMechanicalSlice<'_>> = mech_meshes
        .iter()
        .map(
            |(mesh, place, pick_id, default_opacity)| model_scene::AssemblyMechanicalSlice {
                mesh,
                place: *place,
                pick_id: *pick_id,
                default_opacity: *default_opacity,
                xray: input.display.mechanical_xray,
            },
        )
        .collect();

    // Reuse per-board packed cache when single-board or shared `assembly_packed` across frames.
    if let Some(first_key) = active_keys.first()
        && active_keys.len() == 1
        && let Some(kb) = kept.assembly_boards.get_mut(first_key)
    {
        let scene = model_scene::compose_assembly_scene(
            &board_slices,
            &ic_slices,
            &mech_slices,
            &mut kb.packed,
        )?;
        return Ok((scene, pick_map, stats));
    }
    let scene = model_scene::compose_assembly_scene(
        &board_slices,
        &ic_slices,
        &mech_slices,
        &mut kept.assembly_packed,
    )?;
    Ok((scene, pick_map, stats))
}

struct Built {
    ticket: u64,
    result: Result<(ModelScene, Vec<Source>), String>,
    assembly_picks: Vec<(u64, AssemblyMemberRef)>,
    assembly_stats: AssemblyBuildStats,
}

/// One background thread building native models. Only the newest queued
/// request is built; older ones are skipped, and a board build a newer
/// request replaced stops at its next native command. The last board
/// model stays with the thread, for the next board request to update.
struct Worker {
    sender: Sender<Job>,
    receiver: Receiver<Built>,
}

impl Worker {
    fn start(ctx: egui::Context) -> Self {
        let (sender, jobs) = mpsc::channel::<Job>();
        let (results, receiver) = mpsc::channel();
        std::thread::spawn(sparksmith_core::library::standards::carried(move || {
            let mut kept = Kept::default();
            // A request that came while a meshed board was made.
            let mut next: Option<Job> = None;
            loop {
                let mut job = match next.take() {
                    Some(job) => job,
                    None => match jobs.recv() {
                        Ok(job) => job,
                        Err(_) => break,
                    },
                };
                while let Ok(newer) = jobs.try_recv() {
                    job = newer;
                }
                let ticket = job.ticket();
                let board = matches!(job, Job::Project(..));
                let assembly = matches!(job, Job::Assembly(..));
                // A build that panics (a bug in a dependency) fails its
                // request; the worker goes on with the next one, from no
                // kept model, so the view never waits on a dead worker.
                let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if assembly {
                        let started = std::time::Instant::now();
                        let Job::Assembly(_, input, cancel) = job else {
                            return None;
                        };
                        let built = build_assembly(&input, Some(cancel), &mut kept);
                        return Some(match built {
                            Ok((scene, picks, stats)) => {
                                (Ok((scene, Vec::new())), picks, stats, started)
                            }
                            Err(err) => {
                                (Err(err), Vec::new(), AssemblyBuildStats::default(), started)
                            }
                        });
                    }
                    let (_, result) = build(job, &mut kept);
                    // A board's next model is made in a fraction of the
                    // time packing this one takes: once a newer request
                    // waits (a refill after an edit), this one is kept for
                    // that model to update, and not packed or shown.
                    if board
                        && result.is_ok()
                        && let Ok(newer) = jobs.try_recv()
                    {
                        next = Some(newer);
                        return None;
                    }
                    let started = std::time::Instant::now();
                    let result = result.and_then(|(geometry, sources, stack)| {
                        let scene = if board {
                            model_scene::build_with(geometry, &stack, &mut kept.packed)
                        } else {
                            model_scene::build(geometry, &stack)
                        };
                        scene.map(|scene| (scene, sources))
                    });
                    Some((result, Vec::new(), AssemblyBuildStats::default(), started))
                }));
                let (result, assembly_picks, assembly_stats, started) = match made {
                    Ok(Some(made)) => made,
                    Ok(None) => continue,
                    Err(_) => {
                        kept = Kept::default();
                        (
                            Err("The 3D model could not be built (internal error)".to_owned()),
                            Vec::new(),
                            AssemblyBuildStats::default(),
                            std::time::Instant::now(),
                        )
                    }
                };
                if std::env::var_os("SPARKSMITH_TIMINGS").is_some() {
                    eprintln!(
                        "sparksmith: model {ticket} packed for drawing in {:.2} s",
                        started.elapsed().as_secs_f64()
                    );
                }
                if results
                    .send(Built {
                        ticket,
                        result,
                        assembly_picks,
                        assembly_stats,
                    })
                    .is_err()
                {
                    break;
                }
                ctx.request_repaint();
            }
        }));
        Self { sender, receiver }
    }
}

/// The board's drawn scene as the model worker makes it for the window
/// (the live model and its marking decals, packed for drawing), for tests
/// that draw what the window draws; and the drawn geometry.
#[cfg(test)]
pub(crate) fn live_board(
    project: &Project,
) -> Result<(ModelScene, Vec<sparksmith_solidcraft::scene::Geometry>), String> {
    let job = Job::Project(
        0,
        Arc::new(project.clone()),
        Arc::new(AtomicBool::new(false)),
    );
    let (_, built) = build(job, &mut Kept::default());
    let (geometry, _, stack) = built?;
    let scene = model_scene::build(geometry.clone(), &stack).map_err(|e| e.to_string())?;
    Ok((scene, geometry))
}

pub enum Status {
    Idle,
    Building,
    Ready,
    Failed(String),
}

/// How the canvas shows a requested model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    /// Nothing of the requested kind was shown yet: a status message only.
    Blank,
    /// The last model of the same kind, under an "Updating" or error note;
    /// picks on it are ignored.
    Stale,
    /// Exactly the requested model.
    Current,
}

/// A project model is never shown for a package or assembly request or the other way
/// round; a shown model of the right kind stays up while a newer one builds.
pub fn display(shown: Option<&ModelKey>, requested: &ModelKey, ready: bool) -> Display {
    match shown {
        Some(shown) if shown == requested && ready => Display::Current,
        Some(shown) if shown.kind_slot() == requested.kind_slot() => Display::Stale,
        _ => Display::Blank,
    }
}

/// How long a board must stay unchanged before its 3D model is prepared in
/// the background: a drag or a burst of edits is built once, at its end.
pub const PREFETCH_DELAY: Duration = Duration::from_millis(350);

/// The debounce of background model preparation: what was last asked for,
/// and since when (seconds of input time).
#[derive(Default)]
pub struct Prefetch {
    pending: Option<(ModelKey, f64)>,
}

/// What [`Prefetch::due`] says to do now.
#[derive(Debug, PartialEq)]
pub enum Due {
    /// Already requested (or built): nothing to do.
    Nothing,
    /// Build it now.
    Build,
    /// Ask again after this long.
    Wait(Duration),
}

impl Prefetch {
    /// Whether `key`, wanted at `now`, is due to be built, given what the
    /// worker was last asked for.
    pub fn due(&mut self, key: &ModelKey, now: f64, requested: Option<&ModelKey>) -> Due {
        if requested == Some(key) {
            self.pending = None;
            return Due::Nothing;
        }
        let delay = PREFETCH_DELAY.as_secs_f64();
        match &self.pending {
            Some((pending, since)) if pending == key => {
                let left = delay - (now - since);
                if left <= 0.0 || !left.is_finite() {
                    self.pending = None;
                    Due::Build
                } else {
                    Due::Wait(Duration::from_secs_f64(left.min(delay)))
                }
            }
            _ => {
                self.pending = Some((key.clone(), now));
                Due::Wait(PREFETCH_DELAY)
            }
        }
    }
}

pub struct SceneController {
    worker: Worker,
    pub viewport: Viewport,
    prefetch: Prefetch,
    /// Stops the board build in flight once a newer request replaces it.
    cancel: Option<Arc<AtomicBool>>,
    ticket: u64,
    key: Option<ModelKey>,
    /// Requests sent to the worker and not answered yet, oldest first.
    sent: Vec<(u64, ModelKey)>,
    shown: Option<ModelKey>,
    /// The request whose model is shown.
    shown_ticket: u64,
    sources: Vec<Source>,
    /// Mapping from pick IDs in the active live Assembly 3D scene to member refs.
    assembly_picks: Vec<(u64, AssemblyMemberRef)>,
    assembly_stats: AssemblyBuildStats,
    status: Status,
    /// The camera each kind of model (board=0, package=1, assembly=2) was last seen with,
    /// so switching workspaces keeps each view's framing.
    cameras: [Option<sparksmith_solidcraft::viewport::Camera>; 3],
    /// Another document was opened: its first board model is framed.
    fit_board: bool,
    /// The component whose package the Part view shows; another one's
    /// first model is framed (`fit_package`), never seen through the
    /// previous component's camera.
    package_subject: Option<sparksmith_core::DefinitionId>,
    fit_package: bool,
    fit_assembly: bool,
    /// Results taken from the worker, current or dropped.
    #[cfg(test)]
    received: u64,
}

impl SceneController {
    pub fn new(ctx: egui::Context, viewport: Viewport) -> Self {
        Self {
            worker: Worker::start(ctx),
            viewport,
            prefetch: Prefetch::default(),
            cancel: None,
            ticket: 0,
            key: None,
            sent: Vec::new(),
            shown: None,
            shown_ticket: 0,
            sources: vec![],
            assembly_picks: Vec::new(),
            assembly_stats: AssemblyBuildStats::default(),
            status: Status::Idle,
            cameras: [None; 3],
            fit_board: false,
            package_subject: None,
            fit_package: false,
            fit_assembly: true,
            #[cfg(test)]
            received: 0,
        }
    }

    /// Another project was opened (or a new one made): the board camera
    /// kept was the previous project's, so the new board's first model is
    /// framed instead. Later models of it keep the camera.
    ///
    /// Nothing of the previous project is shown again: a build in flight
    /// stops at its next native command, a result still to come (an update
    /// always finishes) is dropped, and the view shows the building state
    /// until the opened project's own model arrives.
    pub fn document_opened(&mut self) {
        self.cameras[0] = None;
        self.cameras[2] = None;
        self.fit_board = true;
        self.fit_assembly = true;
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        match self.ticket.checked_add(1) {
            Some(ticket) => {
                self.ticket = ticket;
                self.status = Status::Idle;
            }
            None => self.status = Status::Failed("model request identity exhausted".into()),
        }
        self.key = None;
        self.sent.clear();
        self.shown = None;
        self.sources.clear();
        self.assembly_picks.clear();
        self.prefetch = Prefetch::default();
    }

    /// The Part view shows the package of component `subject`. When that
    /// is another component than before (a part just made, or another one
    /// opened), its first model is framed: the package camera kept was the
    /// other part's, and may look past this one. Later models of it (an
    /// edit) keep the camera the person left.
    pub fn package_subject(&mut self, subject: Option<sparksmith_core::DefinitionId>) {
        if subject != self.package_subject {
            self.package_subject = subject;
            self.cameras[1] = None;
            self.fit_package = true;
        }
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    /// How the viewport can show `key` now.
    pub fn display(&self, key: &ModelKey) -> Display {
        display(
            self.shown.as_ref(),
            key,
            matches!(self.status, Status::Ready),
        )
    }

    /// Ask for a model of `key` unless it is already requested. A package
    /// preview of a library model needs its `library` asset
    /// ([`library_asset`]), resolved only for a new request; a missing one
    /// is shown as the failure.
    pub fn request(
        &mut self,
        key: ModelKey,
        package: Option<&PackageDefinition>,
        library: impl FnOnce() -> Result<Option<LibraryAsset>, String>,
    ) {
        if self.key.as_ref() == Some(&key) {
            return;
        }
        let Some(ticket) = self.ticket.checked_add(1) else {
            self.status = Status::Failed("model request identity exhausted".into());
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let job = match (&key, package) {
            (ModelKey::Project(project), _) => {
                Job::Project(ticket, Arc::clone(project), Arc::clone(&cancel))
            }
            (ModelKey::Package(_), Some(package)) => match library() {
                Ok(library) => {
                    Job::Package(ticket, Box::new(package.clone()), library.map(Box::new))
                }
                Err(error) => {
                    self.ticket = ticket;
                    self.key = Some(key);
                    self.status = Status::Failed(error);
                    return;
                }
            },
            (ModelKey::Package(_), None) | (ModelKey::Assembly(_), _) => return,
        };
        match self.worker.sender.send(job) {
            Ok(()) => {
                if let Some(previous) = self.cancel.replace(cancel) {
                    previous.store(true, Ordering::Relaxed);
                }
                self.ticket = ticket;
                self.sent.push((ticket, key.clone()));
                self.key = Some(key);
                self.status = Status::Building;
            }
            Err(error) => self.status = Status::Failed(error.to_string()),
        }
    }

    /// Ask for a live multi-board 3D assembly model unless its fingerprint is already
    /// requested. Camera orbit/pan/zoom leaves the fingerprint unchanged and triggers
    /// ZERO geometry rebuilds; gizmo drags & explode changes reuse `KeptBoard` caches.
    pub fn request_assembly(&mut self, input: AssemblySceneInput) {
        let key = ModelKey::Assembly(input.fingerprint);
        if self.key.as_ref() == Some(&key) {
            return;
        }
        let Some(ticket) = self.ticket.checked_add(1) else {
            self.status = Status::Failed("model request identity exhausted".into());
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let job = Job::Assembly(ticket, Box::new(input), Arc::clone(&cancel));
        match self.worker.sender.send(job) {
            Ok(()) => {
                if let Some(previous) = self.cancel.replace(cancel) {
                    previous.store(true, Ordering::Relaxed);
                }
                self.ticket = ticket;
                self.sent.push((ticket, key.clone()));
                self.key = Some(key);
                self.status = Status::Building;
            }
            Err(error) => self.status = Status::Failed(error.to_string()),
        }
    }

    /// Resolve a 3D viewport pick ID in the active live Assembly scene to its member.
    pub fn assembly_member(&self, pick_id: u64) -> Option<&AssemblyMemberRef> {
        self.assembly_picks
            .iter()
            .find(|(id, _)| *id == pick_id)
            .map(|(_, member)| member)
    }

    /// Pick IDs belonging to `member` in the active live Assembly scene.
    pub fn assembly_pick_ids_for(&self, member: &AssemblyMemberRef) -> Vec<u64> {
        self.assembly_picks
            .iter()
            .filter(|(_, m)| m == member)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Highlight one selected member in the live Assembly 3D scene without rebuilding geometry.
    pub fn highlight_assembly_member(&mut self, selected: Option<&AssemblyMemberRef>) {
        let ids = selected
            .map(|m| self.assembly_pick_ids_for(m))
            .unwrap_or_default();
        self.viewport
            .highlight_selected_grouped(ids.clone(), ids, Vec::new());
        self.viewport.set_focus(Vec::new());
    }

    /// Center the 3D camera on `at_mm` without triggering any geometry rebuild.
    pub fn focus_assembly_point(&mut self, at_mm: [f64; 3]) {
        let mut cam = self.viewport.camera();
        cam.target = sparksmith_solidcraft::geom::Vec3::new(at_mm[0], at_mm[1], at_mm[2]);
        if !cam.distance.is_finite() || cam.distance > 90.0 {
            cam.distance = 45.0;
        }
        self.viewport.set_camera(cam);
    }

    /// Build/reuse diagnostics from the most recent completed assembly job.
    #[cfg(test)]
    pub fn assembly_stats(&self) -> AssemblyBuildStats {
        self.assembly_stats
    }

    /// Prepare the board's model in the background while it is edited in
    /// 2D, once it has stayed unchanged for [`PREFETCH_DELAY`], so opening
    /// the 3D view shows it at once (or the last one, updating). Returns
    /// when to look again, if the board is still settling.
    pub fn prefetch(&mut self, key: ModelKey, now: f64) -> Option<Duration> {
        match self.prefetch.due(&key, now, self.key.as_ref()) {
            Due::Nothing => None,
            Due::Build => {
                self.request(key, None, || Ok(None));
                None
            }
            Due::Wait(wait) => Some(wait),
        }
    }

    /// Apply finished builds of the latest request, and of an earlier one
    /// of the same document and kind that is newer than the model shown.
    pub fn receive(&mut self) {
        while let Ok(built) = self.worker.receiver.try_recv() {
            #[cfg(test)]
            {
                self.received += 1;
            }
            // The request this answers, and those the worker skipped before it.
            let at = self
                .sent
                .partition_point(|(ticket, _)| *ticket <= built.ticket);
            let answered = self.sent.drain(..at).next_back();
            let current = built.ticket == self.ticket;
            // An earlier request of this document, finished while a newer
            // one is made, is newer than the model shown: it is shown, still
            // under the "Updating" note (an edit's model updated in place is
            // shown while its refilled fills are built in the background).
            let key = match answered {
                Some((ticket, key)) if ticket == built.ticket => key,
                _ => continue,
            };
            let kind = |k: &ModelKey| k.kind_slot();
            let earlier = !current
                && built.ticket > self.shown_ticket
                && self.key.as_ref().map(kind) == Some(kind(&key));
            if !current && !earlier {
                continue;
            }
            match built.result {
                Ok((scene, sources)) => {
                    let was = self.shown.as_ref().map(ModelKey::kind_slot);
                    let now = Some(kind(&key));
                    let empty = scene.bounds.is_empty();
                    self.viewport.set_model(scene);
                    if self.fit_board && now == Some(0) {
                        if let Some(was_slot) = was
                            && was_slot != 0
                        {
                            self.cameras[was_slot] = Some(self.viewport.camera());
                        }
                        self.fit_board = false;
                        self.viewport.fit();
                    } else if self.fit_package && now == Some(1) {
                        if let Some(was_slot) = was
                            && was_slot != 1
                        {
                            self.cameras[was_slot] = Some(self.viewport.camera());
                        }
                        // A model with nothing to frame waits for the next.
                        self.fit_package = empty;
                        self.viewport.fit();
                    } else if self.fit_assembly && now == Some(2) {
                        if let Some(was_slot) = was
                            && was_slot != 2
                        {
                            self.cameras[was_slot] = Some(self.viewport.camera());
                        }
                        self.fit_assembly = empty;
                        self.viewport.fit();
                    } else if was != now {
                        if let Some(was_slot) = was {
                            self.cameras[was_slot] = Some(self.viewport.camera());
                        }
                        match now.and_then(|slot| self.cameras[slot]) {
                            Some(camera) => self.viewport.set_camera(camera),
                            None => self.viewport.fit(),
                        }
                    }
                    self.sources = sources;
                    self.assembly_picks = built.assembly_picks;
                    self.assembly_stats = built.assembly_stats;
                    self.shown = Some(key);
                    self.shown_ticket = built.ticket;
                    if current {
                        self.status = Status::Ready;
                    }
                }
                Err(error) if current => self.status = Status::Failed(error),
                // An earlier request's failure: the newer one decides.
                Err(_) => {}
            }
        }
    }

    /// Highlight every body of the selected instance, track, via or net;
    /// the selected object's in a stronger tint than its net's. `lit` (what
    /// a table row hovers) takes the net's tint. An overlay only: the model
    /// is not rebuilt.
    pub fn highlight(
        &mut self,
        chosen: &crate::pcb_editor::Group,
        hole: Option<sparksmith_core::model::board::BoardFeatureId>,
        net: Option<Id>,
        lit: &crate::pcb_editor::Group,
        ties: &crate::ties::Focus,
    ) {
        let mut ids = Vec::new();
        let mut selected = Vec::new();
        let mut ring_groups = Vec::new();
        let mut part_groups: std::collections::HashMap<Id, u64> = Default::default();
        // What following the net keeps solid: the net's bodies and the
        // selected ones, while a net or a track or via is chosen (not what
        // a row only lights).
        let mut focus = Vec::new();
        let mut copper = net.is_some() || !ties.nets.is_empty();
        for s in &self.sources {
            let picked = s.hole.as_ref().is_some_and(|h| Some(h.id) == hole)
                || (picks(s, chosen) && ties.includes(s));
            let on_net = s
                .net
                .is_some_and(|n| net == Some(n) || ties.nets.contains(&n))
                || s.tie
                    .as_ref()
                    .is_some_and(|b| net.is_some_and(|n| b.nets.contains(&n)));
            if picked {
                selected.push(s.pick_id);
                // Bodies and pads of the same selected part share one ring
                // group so small pads do not draw rings over a visible part.
                let group = match s.instance {
                    Some(instance) => *part_groups.entry(instance).or_insert(s.pick_id),
                    None => s.pick_id,
                };
                ring_groups.push(group);
                copper |= s.track.is_some() || s.via.is_some();
            }
            if picked || on_net {
                focus.push(s.pick_id);
            }
            if picked || on_net || picks(s, lit) {
                ids.push(s.pick_id);
            }
        }
        self.viewport
            .highlight_selected_grouped(ids, selected, ring_groups);
        self.viewport
            .set_focus(if copper { focus } else { Vec::new() });
    }

    /// The pick identities of every body of the selected parts, tracks,
    /// vias and fills (without their nets).
    pub fn selected_items(&self, chosen: &crate::pcb_editor::Group) -> Vec<u64> {
        self.sources
            .iter()
            .filter(|s| picks(s, chosen))
            .map(|s| s.pick_id)
            .collect()
    }

    /// The pick shared by all rings and the barrel of the inspected hole.
    pub fn hole_pick(&self, id: sparksmith_core::model::board::BoardFeatureId) -> Option<u64> {
        self.sources
            .iter()
            .find(|s| s.hole.as_ref().is_some_and(|h| h.id == id))
            .map(|s| s.pick_id)
    }

    /// How many models were asked for: each one a build or an update.
    #[cfg(test)]
    pub fn requests(&self) -> u64 {
        self.ticket
    }

    /// The electronics object a pick identifies.
    pub fn source(&self, pick: u64) -> Option<&Source> {
        self.sources.iter().find(|s| s.pick_id == pick)
    }
}

/// Whether the body `s` belongs to a chosen part, track, via or fill.
pub(crate) fn picks(s: &Source, chosen: &crate::pcb_editor::Group) -> bool {
    s.instance.is_some_and(|id| chosen.parts.contains(&id))
        || s.track.is_some_and(|id| chosen.tracks.contains(&id))
        || s.via.is_some_and(|id| chosen.vias.contains(&id))
        || s.fill.is_some_and(|id| chosen.fills.contains(&id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::library::{Definition, DraftEdit};
    use sparksmith_core::{
        DefinitionKind, Engine, LibraryCommand, Operation, layout::LayoutCommand,
    };

    fn demo_package() -> Result<PackageDefinition, Box<dyn std::error::Error>> {
        Ok(Engine::demo()?.project().library.packages[0]
            .definition
            .clone())
    }

    #[test]
    fn project_keys_follow_identity_so_draft_edits_keep_the_board_model()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let key = ModelKey::Project(Arc::clone(engine.project_arc()));
        let mut draft = engine
            .drafts()
            .items
            .iter()
            .find(|d| d.definition.kind() == DefinitionKind::Package)
            .cloned()
            .ok_or("demo package draft")?;
        if let Definition::Package(package) = &mut draft.definition {
            package.envelope_nm[0] =
                package.envelope_nm[0].checked_add(sparksmith_core::units::Nm::new(1_000_000)?)?;
        }
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Edit {
                edits: vec![DraftEdit {
                    id: draft.id,
                    meta: draft.meta,
                    definition: draft.definition,
                }],
            }),
        )?;
        assert_eq!(key, ModelKey::Project(Arc::clone(engine.project_arc())));
        let instance = engine.project().instances[0].id;
        engine.apply(
            engine.revision(),
            Operation::Layout(LayoutCommand::MoveParts {
                moves: vec![sparksmith_core::layout::arrange::PartMove {
                    instance,
                    position: [12.0, 12.0],
                    rotation_deg: 0.0,
                    layer: sparksmith_core::Layer::Top,
                }],
                copper: None,
            }),
        )?;
        assert_ne!(key, ModelKey::Project(Arc::clone(engine.project_arc())));
        engine.undo()?;
        assert_eq!(key, ModelKey::Project(Arc::clone(engine.project_arc())));
        Ok(())
    }

    #[test]
    fn stale_models_stay_up_only_for_their_own_kind() -> Result<(), Box<dyn std::error::Error>> {
        let project = ModelKey::Project(Arc::new(Engine::demo()?.project().clone()));
        let newer = ModelKey::Project(Arc::new(Engine::demo()?.project().clone()));
        let package = ModelKey::package(&demo_package()?).ok_or("package key")?;
        assert_eq!(display(None, &project, false), Display::Blank);
        assert_eq!(display(Some(&project), &project, true), Display::Current);
        assert_eq!(display(Some(&project), &project, false), Display::Stale);
        assert_eq!(display(Some(&project), &newer, true), Display::Stale);
        // A Part preview never shows the board, nor the board a preview.
        assert_eq!(display(Some(&project), &package, true), Display::Blank);
        assert_eq!(display(Some(&package), &project, true), Display::Blank);
        Ok(())
    }

    #[test]
    fn a_settling_board_is_prepared_once_after_it_stops_changing()
    -> Result<(), Box<dyn std::error::Error>> {
        let first = ModelKey::Project(Arc::new(Engine::demo()?.project().clone()));
        let edited = ModelKey::Project(Arc::new(Engine::demo()?.project().clone()));
        let mut prefetch = Prefetch::default();
        let delay = PREFETCH_DELAY.as_secs_f64();
        // Each change restarts the wait; nothing is built mid-gesture.
        assert_eq!(prefetch.due(&first, 0.0, None), Due::Wait(PREFETCH_DELAY));
        assert!(matches!(
            prefetch.due(&first, delay / 2.0, None),
            Due::Wait(_)
        ));
        assert_eq!(
            prefetch.due(&edited, delay * 0.9, None),
            Due::Wait(PREFETCH_DELAY)
        );
        assert!(matches!(
            prefetch.due(&edited, delay * 1.5, None),
            Due::Wait(_)
        ));
        // Unchanged for the delay: built once, then never asked again.
        assert_eq!(prefetch.due(&edited, delay * 2.0, None), Due::Build);
        assert_eq!(
            prefetch.due(&edited, delay * 3.0, Some(&edited)),
            Due::Nothing
        );
        assert_eq!(
            prefetch.due(&edited, delay * 9.0, Some(&edited)),
            Due::Nothing
        );
        Ok(())
    }

    #[test]
    fn edited_package_previews_get_new_keys() -> Result<(), Box<dyn std::error::Error>> {
        let mut package = demo_package()?;
        let key = ModelKey::package(&package);
        package.envelope_nm[0] =
            package.envelope_nm[0].checked_add(sparksmith_core::units::Nm::new(1_000_000)?)?;
        assert_ne!(key, ModelKey::package(&package));
        Ok(())
    }

    /// The worker keeps the board it built and makes the next board from
    /// it: an edited board's model is the edited board's.
    #[test]
    fn worker_makes_an_edited_board_from_the_last_one() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let worker = Worker::start(egui::Context::default());
        let project = Engine::demo()?.project().clone();
        let mut edited = project.clone();
        let moved = edited.placements[0].instance;
        edited.placements[0].position.x_nm = edited.placements[0]
            .position
            .x_nm
            .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(2.0)?)?;
        let wait = |ticket: u64| -> Result<Built, Box<dyn std::error::Error>> {
            loop {
                let built = worker
                    .receiver
                    .recv_timeout(std::time::Duration::from_secs(60))?;
                if built.ticket == ticket {
                    return Ok(built);
                }
            }
        };
        let flag = || Arc::new(AtomicBool::new(false));
        worker
            .sender
            .send(Job::Project(1, Arc::new(project), flag()))?;
        let first = wait(1)?.result?;
        worker
            .sender
            .send(Job::Project(2, Arc::new(edited.clone()), flag()))?;
        let (scene, sources) = wait(2)?.result?;
        let fresh = sparksmith_solidcraft::project::build_flat(
            &edited,
            &SourceCache::default(),
            None,
            Flat::Meshed,
        )?;
        assert_eq!(sources.len(), first.1.len());
        assert_eq!(scene.geometry.len(), fresh.geometry.len());
        // The moved part's body is where the edited board has it.
        let pick = sources
            .iter()
            .find(|s| s.instance == Some(moved) && s.pad.is_none())
            .map(|s| s.pick_id)
            .ok_or("moved part")?;
        let min_x = |geometry: &[sparksmith_solidcraft::scene::Geometry]| {
            geometry
                .iter()
                .filter(|g| g.item == Some(pick) && !g.kind.is_appearance())
                .map(|g| g.min[0])
                .fold(f64::MAX, f64::min)
        };
        assert!((min_x(&scene.geometry) - min_x(&fresh.geometry)).abs() < 1e-6);
        assert!((min_x(&scene.geometry) - min_x(&first.0.geometry) - 2.0).abs() < 1e-6);
        Ok(())
    }

    /// An undo needs no kept model: the worker keeps the last board model
    /// only, and the board an undo or redo returns to is made from it, as
    /// any edit's. The undone board shares every mesh with the edited one
    /// but the track the undo changed back, whose mesh is made again (no
    /// earlier model held it), and it draws the board as it was.
    #[test]
    fn an_undo_is_made_from_the_last_model_and_keeps_no_other()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let project = Arc::new(Engine::showcase()?.project().clone());
        let mut edited = (*project).clone();
        let track = edited.tracks.first_mut().ok_or("a track")?;
        track.width_nm = track
            .width_nm
            .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(0.05)?)?;
        let edited = Arc::new(edited);
        let flag = || Arc::new(AtomicBool::new(false));
        let mut kept = Kept::default();
        let mut made = |board: &Arc<Project>| {
            build(Job::Project(0, Arc::clone(board), flag()), &mut kept)
                .1
                .map(|(geometry, _, _)| geometry)
        };
        // The drawn bodies' meshes, by identity.
        let meshes = |geometry: &[sparksmith_solidcraft::scene::Geometry]| {
            geometry
                .iter()
                .filter(|g| !g.kind.is_appearance())
                .map(|g| Arc::as_ptr(&g.mesh) as usize)
                .collect::<std::collections::HashSet<_>>()
        };
        let boxes = |geometry: &[sparksmith_solidcraft::scene::Geometry]| {
            geometry
                .iter()
                .filter(|g| !g.kind.is_appearance())
                .map(|g| format!("{:?} {:?} {:?} {:?}", g.kind, g.item, g.min, g.max))
                .collect::<Vec<_>>()
        };
        let first = made(&project)?;
        let second = made(&edited)?;
        let undone = made(&project)?;
        assert_eq!(boxes(&undone), boxes(&first), "the board as it was");
        let (first, second, undone) = (meshes(&first), meshes(&second), meshes(&undone));
        assert_eq!(
            undone.difference(&second).count(),
            1,
            "made from the edited board's model: the track's mesh alone is new"
        );
        assert!(
            undone.difference(&first).count() >= 1,
            "not an earlier model shown again"
        );
        assert!(
            kept.board.as_ref().is_some_and(
                |(board, model)| Arc::ptr_eq(board, &project) && model.native().is_none()
            ),
            "one board model kept, with no native design of the board"
        );
        Ok(())
    }

    /// The worker meshes the board's flat bodies from the board plan: the
    /// same objects are drawn and picked as from the exact model, the
    /// laminate is one body per slab, and a track edit keeps every other mesh.
    #[test]
    fn the_worker_meshes_the_boards_flat_bodies() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        use sparksmith_solidcraft::material::BodyKind;
        let project = Arc::new(Engine::showcase()?.project().clone());
        let mut edited = (*project).clone();
        let track = edited.tracks.first_mut().ok_or("a track")?;
        track.width_nm = track
            .width_nm
            .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(0.05)?)?;
        let edited = Arc::new(edited);
        let flag = || Arc::new(AtomicBool::new(false));
        let mut kept = Kept::default();
        let made = |board: &Arc<Project>, kept: &mut Kept| {
            build(Job::Project(0, Arc::clone(board), flag()), kept)
                .1
                .map(|(geometry, sources, _)| (geometry, sources))
        };
        let copper = |kind: BodyKind| {
            matches!(
                kind,
                BodyKind::Substrate
                    | BodyKind::PadCopper
                    | BodyKind::CopperTrack
                    | BodyKind::ViaCopper
                    | BodyKind::FillCopper
            )
        };
        // What each flat body is picked as, once each.
        let picked =
            |(geometry, sources): &(Vec<sparksmith_solidcraft::scene::Geometry>, Vec<Source>)| {
                let mut out: Vec<String> = geometry
                    .iter()
                    .filter(|g| copper(g.kind))
                    .map(|g| {
                        let source = g.item.and_then(|p| sources.iter().find(|s| s.pick_id == p));
                        format!(
                            "{:?} {}",
                            g.kind,
                            source.map_or("board", |s| s.label.as_str())
                        )
                    })
                    .collect();
                out.sort();
                out.dedup();
                out
            };
        let exact = sparksmith_solidcraft::project::build(&project)?;
        let exact = (exact.geometry, exact.sources);
        let meshed = made(&project, &mut kept)?;
        assert_eq!(
            kept.board.as_ref().map(|(_, m)| m.flat()),
            Some(Flat::Meshed)
        );
        assert_eq!(picked(&meshed), picked(&exact));
        let laminate = |geometry: &[sparksmith_solidcraft::scene::Geometry]| {
            geometry
                .iter()
                .filter(|g| g.kind == BodyKind::Substrate)
                .count()
        };
        assert!(laminate(&exact.0) > 1, "the exact model's slabs");
        let slabs = sparksmith_solidcraft::project::plan::of(&project)?
            .laminate
            .len();
        assert_eq!(laminate(&meshed.0), slabs, "the laminate drawn per slab");
        // A track made wider: every flat mesh but that track's is kept.
        let meshes = |geometry: &[sparksmith_solidcraft::scene::Geometry]| {
            geometry
                .iter()
                .filter(|g| copper(g.kind))
                .map(|g| Arc::as_ptr(&g.mesh) as usize)
                .collect::<std::collections::HashSet<_>>()
        };
        let wider = made(&edited, &mut kept)?;
        let (before, after) = (meshes(&meshed.0), meshes(&wider.0));
        assert_eq!(
            after.difference(&before).count(),
            1,
            "the wider track's mesh alone is new"
        );
        Ok(())
    }

    /// Demo run 3, item 1: an edit's model, updated in place, is shown as
    /// soon as it is made, although the board changed again meanwhile (its
    /// stale fills refilled and stored) and that board's model is still
    /// being made: under the "Updating" note, until the newer one comes.
    /// A model older than the one shown never replaces it.
    #[test]
    fn an_earlier_requests_model_is_shown_while_a_newer_one_is_made()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut scene = SceneController::new(
            egui::Context::default(),
            crate::viewport::Viewport::detached(),
        );
        // The worker's side, answered by hand.
        let (sender, jobs) = mpsc::channel::<Job>();
        let (results, receiver) = mpsc::channel();
        scene.worker = Worker { sender, receiver };
        let board = |dx: f64| -> Result<Arc<Project>, Box<dyn std::error::Error>> {
            let mut project = Engine::demo()?.project().clone();
            project.placements[0].position.x_nm = project.placements[0]
                .position
                .x_nm
                .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(dx)?)?;
            Ok(Arc::new(project))
        };
        let (edited, refilled) = (board(1.0)?, board(2.0)?);
        let made = |project: &Arc<Project>| -> Result<Built, Box<dyn std::error::Error>> {
            let job = Job::Project(0, Arc::clone(project), Arc::new(AtomicBool::new(false)));
            let (_, built) = build(job, &mut Kept::default());
            let (geometry, sources, stack) = built?;
            Ok(Built {
                ticket: 0,
                result: Ok((model_scene::build(geometry, &stack)?, sources)),
                assembly_picks: Vec::new(),
                assembly_stats: AssemblyBuildStats::default(),
            })
        };
        let key = |project: &Arc<Project>| ModelKey::Project(Arc::clone(project));
        scene.request(key(&edited), None, || Ok(None));
        scene.request(key(&refilled), None, || Ok(None));
        assert_eq!(jobs.try_iter().count(), 2);
        assert_eq!(scene.display(&key(&refilled)), Display::Blank);
        // The edit's model comes first.
        results.send(Built {
            ticket: 1,
            ..made(&edited)?
        })?;
        scene.receive();
        assert_eq!(scene.shown, Some(key(&edited)));
        assert_eq!(scene.display(&key(&refilled)), Display::Stale);
        assert!(matches!(scene.status(), Status::Building));
        // Then the refilled board's.
        results.send(Built {
            ticket: 2,
            ..made(&refilled)?
        })?;
        scene.receive();
        assert_eq!(scene.display(&key(&refilled)), Display::Current);
        // An answer to a request older than the one shown is dropped.
        scene.request(key(&edited), None, || Ok(None));
        scene.request(key(&refilled), None, || Ok(None));
        results.send(Built {
            ticket: 4,
            ..made(&refilled)?
        })?;
        results.send(Built {
            ticket: 3,
            ..made(&edited)?
        })?;
        scene.receive();
        assert_eq!(scene.display(&key(&refilled)), Display::Current);
        Ok(())
    }

    /// A build that panics fails its request, and the worker builds the
    /// next one: the view never waits forever ("Updating") on a dead worker.
    #[test]
    fn a_panicking_build_fails_and_the_worker_goes_on() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let worker = Worker::start(egui::Context::default());
        worker.sender.send(Job::Panic(1))?;
        let wait = std::time::Duration::from_secs(30);
        let failed = worker.receiver.recv_timeout(wait)?;
        assert_eq!(failed.ticket, 1);
        assert!(failed.result.is_err());
        let project = Arc::new(Engine::demo()?.project().clone());
        worker
            .sender
            .send(Job::Project(2, project, Arc::new(AtomicBool::new(false))))?;
        let built = worker.receiver.recv_timeout(wait)?;
        assert_eq!(built.ticket, 2);
        assert!(built.result.is_ok());
        Ok(())
    }

    /// R7-3: boards requested while one is made are not made one by one:
    /// only the newest of them is, and the ones it replaced never answer.
    #[test]
    fn boards_queued_behind_a_build_are_skipped_but_the_newest()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let worker = Worker::start(egui::Context::default());
        let mut board = Engine::demo()?.project().clone();
        let flag = || Arc::new(AtomicBool::new(false));
        for ticket in 1..=4u64 {
            board.placements[0].position.x_nm = board.placements[0]
                .position
                .x_nm
                .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(1.0)?)?;
            worker
                .sender
                .send(Job::Project(ticket, Arc::new(board.clone()), flag()))?;
        }
        let mut answered = Vec::new();
        while let Ok(built) = worker
            .receiver
            .recv_timeout(std::time::Duration::from_secs(60))
        {
            built.result?;
            answered.push(built.ticket);
            if built.ticket == 4 {
                break;
            }
        }
        // The first may have started before the others came.
        assert!(answered == [4] || answered == [1, 4], "{answered:?}");
        Ok(())
    }

    #[test]
    fn worker_builds_only_the_newest_request() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let worker = Worker::start(egui::Context::default());
        let project = Arc::new(Engine::demo()?.project().clone());
        let mut broken = (*project).clone();
        broken.board_size.x_nm = sparksmith_core::units::Nm::ZERO;
        worker.sender.send(Job::Project(
            1,
            Arc::new(broken),
            Arc::new(AtomicBool::new(false)),
        ))?;
        worker
            .sender
            .send(Job::Package(2, Box::new(demo_package()?), None))?;
        let mut last = None;
        while let Ok(built) = worker
            .receiver
            .recv_timeout(std::time::Duration::from_secs(30))
        {
            let done = built.ticket == 2;
            last = Some(built);
            if done {
                break;
            }
        }
        let last = last.ok_or("no build finished")?;
        assert_eq!(last.ticket, 2);
        assert!(last.result.is_ok());
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod fixtures;

#[cfg(test)]
mod open_tests {
    use super::*;
    use sparksmith_solidcraft::material::BodyKind;

    type Fallible<T> = Result<T, Box<dyn std::error::Error>>;

    /// Ask for `key` as the app does each frame and take finished builds,
    /// until it is shown.
    fn show(scene: &mut SceneController, key: &ModelKey) -> Fallible<()> {
        for _ in 0..12_000 {
            scene.request(key.clone(), None, || Ok(None));
            scene.receive();
            if let Status::Failed(error) = scene.status() {
                return Err(error.clone().into());
            }
            if scene.display(key) == Display::Current {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("the model was never shown".into())
    }

    /// Demo run item 7: the board camera kept belongs to the project it
    /// framed. An opened project's first model is framed; its later models
    /// (an edit) keep the camera the person left.
    #[test]
    fn an_opened_project_is_framed_and_its_edits_keep_the_camera() -> Fallible<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut scene = SceneController::new(
            egui::Context::default(),
            crate::viewport::Viewport::detached(),
        );
        let demo = ModelKey::Project(Arc::new(Engine::demo()?.project().clone()));
        show(&mut scene, &demo)?;
        let framed = scene.viewport.camera();
        // The person looks somewhere far off the demo board.
        let mut away = framed;
        away.target.x += 500.0;
        away.distance *= 0.1;
        scene.viewport.set_camera(away);
        scene.document_opened();
        let opened = Engine::showcase()?;
        let opened_key = ModelKey::Project(Arc::clone(opened.project_arc()));
        show(&mut scene, &opened_key)?;
        let fitted = scene.viewport.camera();
        assert_ne!(fitted, away, "the opened board was not framed");
        // An edit of the opened board keeps the camera as it is.
        let mut edited = opened.project().clone();
        edited.placements[0].position.x_nm = edited.placements[0]
            .position
            .x_nm
            .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(1.0)?)?;
        let mut kept = fitted;
        kept.yaw += 0.3;
        scene.viewport.set_camera(kept);
        show(&mut scene, &ModelKey::Project(Arc::new(edited)))?;
        assert_eq!(scene.viewport.camera(), kept);
        Ok(())
    }

    /// Ask for `package`'s preview as the Part view does each frame, until
    /// it is shown.
    fn show_package(scene: &mut SceneController, package: &PackageDefinition) -> Fallible<()> {
        let key = ModelKey::package(package).ok_or("package key")?;
        for _ in 0..12_000 {
            scene.request(key.clone(), Some(package), || Ok(None));
            scene.receive();
            if let Status::Failed(error) = scene.status() {
                return Err(error.clone().into());
            }
            if scene.display(&key) == Display::Current {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("the package was never shown".into())
    }

    /// E2E run 11, finding 5: a component made (or opened) after another
    /// one shows its model framed, not through the camera the previous
    /// part was left with; an edit of it keeps the camera.
    #[test]
    fn another_components_package_is_framed_and_its_edits_keep_the_camera() -> Fallible<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut scene = SceneController::new(
            egui::Context::default(),
            crate::viewport::Viewport::detached(),
        );
        let engine = Engine::demo()?;
        let packages = &engine.project().library.packages;
        let first = packages.first().ok_or("a package")?.definition.clone();
        // Another component's part, three times the size.
        let mut second = first.clone();
        for side in &mut second.envelope_nm {
            *side = side.checked_add(*side)?.checked_add(*side)?;
        }
        let ids = [
            sparksmith_core::DefinitionId(1),
            sparksmith_core::DefinitionId(2),
        ];
        scene.package_subject(ids.first().copied());
        show_package(&mut scene, &first)?;
        // The person looks somewhere far off the first part.
        let mut away = scene.viewport.camera();
        away.target.x += 500.0;
        away.distance *= 0.1;
        scene.viewport.set_camera(away);
        scene.package_subject(ids.get(1).copied());
        show_package(&mut scene, &second)?;
        let framed = scene.viewport.camera();
        assert_ne!(framed, away, "the other component's part was not framed");
        // An edit of the same component keeps the camera.
        let mut edited = second.clone();
        edited.envelope_nm[0] =
            edited.envelope_nm[0].checked_add(sparksmith_core::units::Nm::new(100_000)?)?;
        let mut kept = framed;
        kept.yaw += 0.3;
        scene.viewport.set_camera(kept);
        scene.package_subject(ids.get(1).copied());
        show_package(&mut scene, &edited)?;
        assert_eq!(scene.viewport.camera(), kept);
        Ok(())
    }

    /// Demo run 3, item 2: another project opened while the previous
    /// project's model is still being made never shows that model. The
    /// view shows the building state until the opened project's own model
    /// arrives, and the previous project's result is dropped.
    #[test]
    fn an_opened_project_never_shows_the_previous_projects_model() -> Fallible<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut scene = SceneController::new(
            egui::Context::default(),
            crate::viewport::Viewport::detached(),
        );
        let demo = Engine::demo()?;
        show(
            &mut scene,
            &ModelKey::Project(Arc::clone(demo.project_arc())),
        )?;
        // An edit of the previous project: its model is in the making.
        let mut edited = demo.project().clone();
        edited.placements[0].position.x_nm = edited.placements[0]
            .position
            .x_nm
            .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(1.0)?)?;
        let edited = ModelKey::Project(Arc::new(edited));
        scene.request(edited.clone(), None, || Ok(None));
        assert_eq!(scene.display(&edited), Display::Stale);
        scene.document_opened();
        let opened = Engine::showcase()?;
        let key = ModelKey::Project(Arc::clone(opened.project_arc()));
        // Before the opened project's model is even asked for, nothing of
        // the previous project is shown, also once its model arrives.
        let received = scene.received;
        for _ in 0..12_000 {
            scene.receive();
            assert_eq!(scene.display(&key), Display::Blank);
            assert_eq!(scene.display(&edited), Display::Blank);
            if scene.received > received {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(scene.received > received, "the edit's model never came");
        assert!(scene.shown.is_none(), "the previous project's model");
        assert!(scene.sources.is_empty(), "the previous project's picks");
        for _ in 0..12_000 {
            scene.request(key.clone(), None, || Ok(None));
            scene.receive();
            match scene.display(&key) {
                Display::Current => break,
                shown => assert_eq!(shown, Display::Blank, "another project's model"),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(scene.display(&key), Display::Current);
        // What is shown is the opened board's model, and picks name its
        // objects.
        let fresh = sparksmith_solidcraft::project::build_flat(
            opened.project(),
            &SourceCache::default(),
            None,
            Flat::Meshed,
        )?;
        let model = scene.viewport.shown_model().ok_or("no model")?;
        assert_eq!(scene.sources.len(), fresh.sources.len());
        assert_eq!(
            model
                .geometry
                .iter()
                .filter(|g| !g.kind.is_appearance())
                .count(),
            fresh
                .geometry
                .iter()
                .filter(|g| !g.kind.is_appearance())
                .count()
        );
        Ok(())
    }

    fn component_body(kind: BodyKind) -> bool {
        matches!(
            kind,
            BodyKind::ModelBody
                | BodyKind::PackageBody
                | BodyKind::ChipResistor
                | BodyKind::ChipCapacitor
        )
    }

    /// Opening a file and entering PCB 3D, as the app does it: the demo
    /// board was shown before, the opened board is built on the worker
    /// (from the demo board's model) and published, and the renderer takes
    /// the published scene. Without any edit, every placed part's body is
    /// in the model and drawn: the WROOM-3 module's board, can and antenna
    /// and every showcase part.
    #[test]
    fn an_opened_board_shows_its_component_bodies_without_an_edit() -> Fallible<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let boards = [
            ("WROOM-3", super::fixtures::wroom_board()?),
            ("showcase", Engine::showcase()?),
        ];
        for (name, engine) in boards {
            let mut scene = SceneController::new(
                egui::Context::default(),
                crate::viewport::Viewport::detached(),
            );
            let demo = ModelKey::Project(Arc::new(Engine::demo()?.project().clone()));
            show(&mut scene, &demo)?;
            scene.viewport.take_published();
            let key = ModelKey::Project(Arc::clone(engine.project_arc()));
            show(&mut scene, &key)?;
            let published = scene
                .viewport
                .take_published()
                .ok_or("the opened board was never published")?;
            let model = scene.viewport.shown_model().ok_or("no model")?;
            let drawn: std::collections::HashSet<u64> =
                published.instanced.iter().map(|m| m.key).collect();
            let project = engine.project();
            assert!(!project.placements.is_empty(), "{name}");
            for placement in &project.placements {
                let picks: Vec<u64> = scene
                    .sources
                    .iter()
                    .filter(|s| s.instance == Some(placement.instance) && s.pad.is_none())
                    .map(|s| s.pick_id)
                    .collect();
                let bodies: Vec<usize> = model
                    .geometry
                    .iter()
                    .enumerate()
                    .filter(|(_, g)| {
                        component_body(g.kind) && g.item.is_some_and(|i| picks.contains(&i))
                    })
                    .map(|(i, _)| i)
                    .collect();
                assert!(
                    !bodies.is_empty(),
                    "{name}: instance {} has a body",
                    placement.instance
                );
                for body in bodies {
                    let group = model
                        .instanced
                        .iter()
                        .find(|g| g.bodies.contains(&body))
                        .ok_or("a placed body is drawn instanced")?;
                    assert!(
                        drawn.contains(&group.mesh.key),
                        "{name}: the {:?} of instance {} is in the published scene",
                        model.geometry[body].kind,
                        placement.instance
                    );
                }
            }
            if name == "WROOM-3" {
                let can = model
                    .geometry
                    .iter()
                    .filter(|g| g.kind == BodyKind::ModelBody)
                    .count();
                assert_eq!(can, 3, "the module's board, can and antenna");
            }
        }
        Ok(())
    }

    #[test]
    fn assembly_kept_board_cache_reuses_boards_on_transform_repack_and_rebuilds_only_changed()
    -> Fallible<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let p_main = Arc::new(Engine::demo()?.project().clone());
        let p_daughter = Arc::new(Engine::demo()?.project().clone());

        let mut kept = Kept::default();
        let make_input =
            |fp: u64, dz: f64, rev_daughter: &str, explode: f32, xray: bool| AssemblySceneInput {
                fingerprint: fp,
                boards: vec![
                    AssemblyBoardInput {
                        id: "main".into(),
                        board_slug: "main".into(),
                        revision_hash: "rev-main-1".into(),
                        project: Arc::clone(&p_main),
                        transform: sparksmith_core::geometry::Transform3::IDENTITY,
                        explode_axis: [0.0, 0.0, 1.0],
                        explode_distance_mm: 0.0,
                    },
                    AssemblyBoardInput {
                        id: "daughter".into(),
                        board_slug: "daughter".into(),
                        revision_hash: rev_daughter.into(),
                        project: Arc::clone(&p_daughter),
                        transform: sparksmith_core::geometry::Transform3 {
                            rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                            translation: [0.0, 0.0, dz],
                        },
                        explode_axis: [0.0, 0.0, 1.0],
                        explode_distance_mm: 20.0,
                    },
                ],
                interconnects: Vec::new(),
                mechanicals: vec![AssemblyMechanicalInput {
                    id: "case".into(),
                    transform: sparksmith_core::geometry::Transform3::IDENTITY,
                    default_opacity: 0.4,
                    inner_bounds_mm: Some(([-5.0, -5.0, -5.0], [80.0, 60.0, 30.0])),
                    explode_axis: [0.0, 0.0, 1.0],
                    explode_distance_mm: 35.0,
                    mesh: None,
                }],
                display: AssemblyDisplayOptions {
                    explode_fraction: explode,
                    mechanical_xray: xray,
                    isolated_board: None,
                },
            };

        // 1. Cold build: both boards built and cached.
        let (scene1, picks1, stats1) =
            build_assembly(&make_input(1, 10.0, "rev-d-1", 0.0, false), None, &mut kept)?;
        assert_eq!(stats1.boards_rebuilt, 2);
        assert_eq!(stats1.boards_reused, 0);
        assert!(!stats1.transform_only_repack);
        assert!(!scene1.stream.trans.is_empty(), "translucent shell present");
        assert!(
            picks1
                .iter()
                .any(|(_, m)| *m == AssemblyMemberRef::Board("main".into()))
        );
        assert!(
            picks1
                .iter()
                .any(|(_, m)| *m == AssemblyMemberRef::Mechanical("case".into()))
        );

        // 2. Gizmo drag + explode slider + X-Ray: ZERO board rebuilds (transform-only repack).
        let (scene2, _, stats2) =
            build_assembly(&make_input(2, 14.5, "rev-d-1", 0.5, true), None, &mut kept)?;
        assert_eq!(stats2.boards_rebuilt, 0);
        assert_eq!(stats2.boards_reused, 2);
        assert!(stats2.transform_only_repack);
        assert!(scene2.bounds.max.z > scene1.bounds.max.z);

        // 3. Daughter board revision hash changes: ONLY daughter rebuilds; main stays cached.
        let (_, _, stats3) =
            build_assembly(&make_input(3, 14.5, "rev-d-2", 0.5, true), None, &mut kept)?;
        assert_eq!(stats3.boards_rebuilt, 1);
        assert_eq!(stats3.boards_reused, 1);
        assert!(!stats3.transform_only_repack);

        // 4. Camera move with identical fingerprint triggers ZERO worker requests.
        let mut ctrl = SceneController::new(
            egui::Context::default(),
            crate::viewport::Viewport::detached(),
        );
        let inp = make_input(42, 10.0, "rev-d-1", 0.0, false);
        ctrl.request_assembly(inp.clone());
        let first_req = ctrl.requests();
        ctrl.focus_assembly_point([10.0, 20.0, 5.0]);
        ctrl.request_assembly(inp);
        assert_eq!(
            ctrl.requests(),
            first_req,
            "camera orbit/focus must not trigger assembly geometry rebuild"
        );
        assert_eq!(ctrl.assembly_stats().boards_rebuilt, 0);
        Ok(())
    }
}

#[cfg(test)]
mod coplanar_tests;

#[cfg(test)]
mod edit_timing_tests;

#[cfg(test)]
mod memory_tests;
