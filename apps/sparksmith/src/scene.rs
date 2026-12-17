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

/// Cache key identifying one exact board revision + rigid-flex bend state in a
/// multi-board assembly.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoardCacheKey {
    pub board_slug: String,
    pub revision_hash: String,
    pub bends_hash: u64,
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

/// Hierarchical target identified by a 3D viewport pick ID in a live multi-board
/// assembly scene.
#[derive(Clone, Debug)]
pub enum AssemblyPickTarget {
    /// One specific copper/component/tie/hole body on `board_id`, carrying its
    /// board-local [`Source`] metadata.
    BoardBody { board_id: String, source: Source },
    /// Blank PCB substrate or soldermask body belonging to `board_id`.
    BoardSubstrate { board_id: String },
    /// One individual electrical conductor mesh (per-pin FFC copper trace or gold
    /// contact tab, discrete harness wire, or DirectMate pin contact proxy).
    InterconnectConductor {
        connection_id: String,
        conductor: sparksmith_assembly::AssemblyConductorRef,
    },
    /// Non-conductor interconnect body (e.g. Kapton polyimide coverlay or stiffener).
    InterconnectBody { connection_id: String },
    /// Linked mechanical design shell.
    Mechanical { id: String },
}

impl AssemblyPickTarget {
    /// Top-level selectable assembly member owning this pick target.
    pub fn member(&self) -> AssemblyMemberRef {
        match self {
            Self::BoardBody { board_id, .. } | Self::BoardSubstrate { board_id } => {
                AssemblyMemberRef::Board(board_id.clone())
            }
            Self::InterconnectConductor { connection_id, .. }
            | Self::InterconnectBody { connection_id } => {
                AssemblyMemberRef::Interconnect(connection_id.clone())
            }
            Self::Mechanical { id } => AssemblyMemberRef::Mechanical(id.clone()),
        }
    }
}

/// Hierarchical pick-ID registry for the active live 3D Assembly scene, enabling
/// O(1) resolution from any clicked 3D body to its board/net/conductor and fast
/// collection of all pick IDs for live cross-board net highlighting + X-ray.
#[derive(Clone, Debug, Default)]
pub struct AssemblyPickTable {
    by_pick: std::collections::HashMap<u64, AssemblyPickTarget>,
    board_net_names: std::collections::HashMap<(String, Id), String>,
    by_member: std::collections::HashMap<AssemblyMemberRef, Vec<u64>>,
    by_board_net: std::collections::HashMap<(String, String), Vec<u64>>,
    by_conductor: std::collections::HashMap<sparksmith_assembly::AssemblyConductorRef, Vec<u64>>,
}

impl AssemblyPickTable {
    pub fn insert(&mut self, pick_id: u64, target: AssemblyPickTarget) {
        let member = target.member();
        self.by_member.entry(member).or_default().push(pick_id);
        if let AssemblyPickTarget::InterconnectConductor { conductor, .. } = &target {
            self.by_conductor
                .entry(conductor.clone())
                .or_default()
                .push(pick_id);
        }
        self.by_pick.insert(pick_id, target);
    }

    pub fn register_board_net_name(&mut self, board_id: &str, net_id: Id, net_name: String) {
        self.board_net_names
            .insert((board_id.to_owned(), net_id), net_name);
    }

    pub fn index_board_net_pick(&mut self, board_id: &str, net_name: &str, pick_id: u64) {
        if net_name.is_empty() {
            return;
        }
        self.by_board_net
            .entry((board_id.to_owned(), net_name.to_ascii_lowercase()))
            .or_default()
            .push(pick_id);
    }

    #[cfg(test)]
    pub fn get(&self, pick_id: u64) -> Option<&AssemblyPickTarget> {
        self.by_pick.get(&pick_id)
    }

    pub fn member_of(&self, pick_id: u64) -> Option<AssemblyMemberRef> {
        self.by_pick.get(&pick_id).map(AssemblyPickTarget::member)
    }

    pub fn pick_ids_for_member(&self, member: &AssemblyMemberRef) -> Vec<u64> {
        self.by_member.get(member).cloned().unwrap_or_default()
    }

    pub fn pick_ids_for_board_net(&self, board_id: &str, net_name: &str) -> &[u64] {
        self.by_board_net
            .get(&(board_id.to_owned(), net_name.to_ascii_lowercase()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn pick_ids_for_conductor(
        &self,
        conductor: &sparksmith_assembly::AssemblyConductorRef,
    ) -> &[u64] {
        self.by_conductor
            .get(conductor)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Resolve a clicked 3D pick ID to its index inside `graph.nets`, if the
    /// clicked body is a copper track/pad/via/fill/closed-Net-Tie on a board or
    /// an individual FFC/harness/DirectMate electrical conductor.
    pub fn resolve_cross_board_net(
        &self,
        pick_id: u64,
        graph: &sparksmith_assembly::CrossBoardNetGraph,
    ) -> Option<usize> {
        match self.by_pick.get(&pick_id)? {
            AssemblyPickTarget::BoardBody { board_id, source } => {
                if let Some(net_id) = source.net
                    && let Some(net_name) = self.board_net_names.get(&(board_id.clone(), net_id))
                    && let Some(idx) = graph.nets.iter().position(|n| {
                        n.members.iter().any(|m| {
                            m.board_id == *board_id && m.net_name.eq_ignore_ascii_case(net_name)
                        })
                    })
                {
                    return Some(idx);
                }
                if let Some(tie) = &source.tie {
                    for net_id in &tie.nets {
                        if let Some(net_name) =
                            self.board_net_names.get(&(board_id.clone(), *net_id))
                            && let Some(idx) = graph.nets.iter().position(|n| {
                                n.members.iter().any(|m| {
                                    m.board_id == *board_id
                                        && m.net_name.eq_ignore_ascii_case(net_name)
                                })
                            })
                        {
                            return Some(idx);
                        }
                    }
                }
                None
            }
            AssemblyPickTarget::InterconnectConductor { conductor, .. } => graph
                .nets
                .iter()
                .position(|n| n.conductors.iter().any(|c| c == conductor)),
            AssemblyPickTarget::BoardSubstrate { .. }
            | AssemblyPickTarget::InterconnectBody { .. }
            | AssemblyPickTarget::Mechanical { .. } => None,
        }
    }

    /// Collect every pick ID across all boards (tracks, pads, vias, fills, closed
    /// Net Tie bridges) and all per-pin FFC traces, harness wires, and DirectMate
    /// contact proxies belonging to `cross_net`.
    pub fn collect_cross_board_net_picks(
        &self,
        cross_net: &sparksmith_assembly::CrossBoardNet,
    ) -> Vec<u64> {
        let mut ids: Vec<u64> = Vec::new();
        for member in &cross_net.members {
            ids.extend_from_slice(self.pick_ids_for_board_net(&member.board_id, &member.net_name));
        }
        for tie in &cross_net.intra_board_ties {
            ids.extend_from_slice(self.pick_ids_for_board_net(&tie.board_id, &tie.net_a));
            ids.extend_from_slice(self.pick_ids_for_board_net(&tie.board_id, &tie.net_b));
        }
        for conductor in &cross_net.conductors {
            ids.extend_from_slice(self.pick_ids_for_conductor(conductor));
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    pub fn clear(&mut self) {
        self.by_pick.clear();
        self.board_net_names.clear();
        self.by_member.clear();
        self.by_board_net.clear();
        self.by_conductor.clear();
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = (&u64, &AssemblyPickTarget)> {
        self.by_pick.iter()
    }
}

/// Where a mechanical shell body in the active 3D scene came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MechanicalOwner {
    /// Linked SolidCraft `.sc` enclosure on a single-board PCB (`Project::assembly_links`).
    PcbAssemblyLink {
        link_id: sparksmith_core::model::assembly_link::AssemblyLinkId,
        label: String,
        sc_path: std::path::PathBuf,
        design_path: std::path::PathBuf,
    },
    /// Linked SolidCraft `.sc` mechanical design in a multi-PCB Assembly (`LinkedMechanicalRef::id`).
    AssemblyMechanical {
        mechanical_id: String,
        sc_path: Option<std::path::PathBuf>,
    },
}

/// One pickable mechanical body registered in [`MechanicalPickTable`].
#[derive(Clone, Debug)]
pub struct MechanicalPickEntry {
    pub owner: MechanicalOwner,
    pub body_name: String,
    pub face_names: Arc<[String]>,
    pub face_surfaces: Arc<[Option<sparksmith_solidcraft::mechanical_mesh::MechanicalFaceSurface>]>,
    /// Rigid transform mapping `.sc` world coordinates into the scene's
    /// unexploded world coordinates (board frame for PCB 3D; assembly frame
    /// for Assembly 3D).
    pub to_scene: sparksmith_core::geometry::Transform3,
    /// Current explode displacement applied to this shell in scene mm.
    pub explode_offset_mm: [f64; 3],
}

/// Resolved B-Rep face hit on a rendered SolidCraft `.sc` mechanical shell.
#[derive(Clone, Debug)]
pub struct MechanicalFacePick {
    pub owner: MechanicalOwner,
    pub body_name: String,
    pub face_index: usize,
    /// Persistent SolidCraft face name (`naming::face_names`), when available.
    pub face_name: Option<String>,
    /// Analytic surface in `.sc` world coordinates, when available.
    pub surface: Option<sparksmith_solidcraft::mechanical_mesh::MechanicalFaceSurface>,
    /// Pick point mapped back into `.sc` world coordinates (mm) for `LinkedDesign::trace`.
    pub pick_sc_mm: [f64; 3],
    /// Unexploded scene-space pick point (mm).
    pub point_scene_mm: [f64; 3],
    /// Unexploded scene-space unit outward normal.
    pub normal_scene: [f64; 3],
    /// Geometry index in `ModelScene::geometry` (for `Hovered::Face`).
    pub geometry: usize,
}

/// Shared pick-ID → B-Rep face table for rendered SolidCraft `.sc` mechanical
/// shells across BOTH single-board PCB 3D and multi-PCB Assembly 3D.
#[derive(Clone, Debug, Default)]
pub struct MechanicalPickTable {
    by_pick: std::collections::HashMap<u64, MechanicalPickEntry>,
}

impl MechanicalPickTable {
    pub fn insert(&mut self, pick_id: u64, entry: MechanicalPickEntry) {
        self.by_pick.insert(pick_id, entry);
    }

    pub fn clear(&mut self) {
        self.by_pick.clear();
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.by_pick.is_empty()
    }

    /// Resolve a viewport [`crate::viewport::surface::SurfaceHit`] on a rendered
    /// mechanical shell into its persistent body/face name, analytic surface,
    /// `.sc`-frame pick point, and unexploded scene normal.
    pub fn face_at(
        &self,
        hit: &crate::viewport::surface::SurfaceHit,
    ) -> Option<MechanicalFacePick> {
        let pick_id = hit.item?;
        let entry = self.by_pick.get(&pick_id)?;
        let point_scene_mm = [
            hit.point[0] - entry.explode_offset_mm[0],
            hit.point[1] - entry.explode_offset_mm[1],
            hit.point[2] - entry.explode_offset_mm[2],
        ];
        let inv = invert_rigid_transform(&entry.to_scene);
        let pick_sc_mm = inv.apply(point_scene_mm);
        let face_name = entry
            .face_names
            .get(hit.face)
            .filter(|s| !s.is_empty())
            .cloned();
        let surface = entry.face_surfaces.get(hit.face).copied().flatten();
        let normal_scene = match surface {
            Some(sparksmith_solidcraft::mechanical_mesh::MechanicalFaceSurface::Plane {
                normal,
                ..
            }) => {
                let n = entry.to_scene.apply_vector(normal);
                let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                if len.is_finite() && len > 1e-12 {
                    [n[0] / len, n[1] / len, n[2] / len]
                } else {
                    hit.normal
                }
            }
            _ => hit.normal,
        };
        Some(MechanicalFacePick {
            owner: entry.owner.clone(),
            body_name: entry.body_name.clone(),
            face_index: hit.face,
            face_name,
            surface,
            pick_sc_mm,
            point_scene_mm,
            normal_scene,
            geometry: hit.geometry,
        })
    }
}

/// Invert a rigid [`sparksmith_core::geometry::Transform3`] (`R^T`, `-R^T t`).
pub(crate) fn invert_rigid_transform(
    t: &sparksmith_core::geometry::Transform3,
) -> sparksmith_core::geometry::Transform3 {
    let r = &t.rotation;
    let rt = [
        [r[0][0], r[1][0], r[2][0]],
        [r[0][1], r[1][1], r[2][1]],
        [r[0][2], r[1][2], r[2][2]],
    ];
    let tr = t.translation;
    let inv_t = [
        -(rt[0][0] * tr[0] + rt[0][1] * tr[1] + rt[0][2] * tr[2]),
        -(rt[1][0] * tr[0] + rt[1][1] * tr[1] + rt[1][2] * tr[2]),
        -(rt[2][0] * tr[0] + rt[2][1] * tr[1] + rt[2][2] * tr[2]),
    ];
    sparksmith_core::geometry::Transform3 {
        rotation: rt,
        translation: inv_t,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MechanicalCacheKey {
    canonical_path: std::path::PathBuf,
    modified_ns: u128,
    file_len: u64,
    design_hint: Option<std::path::PathBuf>,
}

/// Cache of loaded SolidCraft `.sc` mechanical designs keyed by
/// `(canonical_path, mtime, file_len, design_hint)` so camera orbiting, board
/// edits, gizmo drags, and `Hidden ↔ XRay ↔ Solid` toggles never re-open `.sc`
/// files on disk.
#[derive(Default)]
pub struct MechanicalDesignCache {
    entries: std::collections::HashMap<
        MechanicalCacheKey,
        Arc<sparksmith_solidcraft::mechanical_mesh::LoadedMechanicalDesign>,
    >,
    bytes_entries: std::collections::HashMap<
        sparksmith_core::ids::ContentHash,
        Arc<sparksmith_solidcraft::mechanical_mesh::LoadedMechanicalDesign>,
    >,
}

impl MechanicalDesignCache {
    fn key_for(
        sc_path: &std::path::Path,
        design_hint: Option<&std::path::Path>,
    ) -> Result<(std::path::PathBuf, MechanicalCacheKey), String> {
        let canonical = std::fs::canonicalize(sc_path).unwrap_or_else(|_| sc_path.to_path_buf());
        let meta = std::fs::metadata(&canonical)
            .map_err(|e| format!("Cannot read '{}': {e}", canonical.display()))?;
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let file_len = meta.len();
        let design_key =
            design_hint.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
        let key = MechanicalCacheKey {
            canonical_path: canonical.clone(),
            modified_ns,
            file_len,
            design_hint: design_key,
        };
        Ok((canonical, key))
    }

    /// Read-only cache lookup for an already-loaded mechanical `.sc` design
    /// (zero disk parsing or SolidCraft evaluation on cache hit).
    pub fn peek(
        &self,
        sc_path: &std::path::Path,
        design_hint: Option<&std::path::Path>,
    ) -> Option<Arc<sparksmith_solidcraft::mechanical_mesh::LoadedMechanicalDesign>> {
        let (_, key) = Self::key_for(sc_path, design_hint).ok()?;
        self.entries.get(&key).map(Arc::clone)
    }

    /// Load (or fetch from cache) all non-excluded mechanical body meshes and
    /// `NamedOrigin` ports from the SolidCraft `.sc` file at `sc_path`.
    pub fn load(
        &mut self,
        sc_path: &std::path::Path,
        design_hint: Option<&std::path::Path>,
    ) -> Result<Arc<sparksmith_solidcraft::mechanical_mesh::LoadedMechanicalDesign>, String> {
        let (canonical, key) = Self::key_for(sc_path, design_hint)?;
        if let Some(hit) = self.entries.get(&key) {
            return Ok(Arc::clone(hit));
        }
        let copy = sparksmith_io::assembly_link::copy(&canonical)
            .map_err(|e| format!("Cannot stage '{}': {e}", canonical.display()))?;
        let (linked, _newer) =
            sparksmith_solidcraft::linked_design::LinkedDesign::open(&copy.path.to_string_lossy())
                .map_err(|e| format!("Cannot open '{}': {e}", canonical.display()))?;
        let board_link =
            design_hint.and_then(|design| linked.board_link(&copy.folder, design).ok());
        let extracted = linked
            .extract_mechanical_bodies(board_link.as_ref())
            .map_err(|e| {
                format!(
                    "Cannot extract mechanical bodies from '{}': {e}",
                    canonical.display()
                )
            })?;
        let loaded = Arc::new(extracted);
        if self.entries.len() >= 32 {
            self.entries.clear();
        }
        self.entries.insert(key, Arc::clone(&loaded));
        Ok(loaded)
    }

    /// Load (or fetch from cache) all mechanical body meshes and `NamedOrigin`
    /// ports from an in-memory `.sc` / `.solidcraft` byte payload (such as an
    /// in-container `mechanical/<id>.sc` archive entry).
    pub fn load_bytes(
        &mut self,
        bytes: &[u8],
    ) -> Result<Arc<sparksmith_solidcraft::mechanical_mesh::LoadedMechanicalDesign>, String> {
        let key = sparksmith_core::interface::assembly_link::file_hash(bytes);
        if let Some(hit) = self.bytes_entries.get(&key) {
            return Ok(Arc::clone(hit));
        }
        let linked = sparksmith_solidcraft::linked_design::LinkedDesign::open_bytes(bytes)
            .map_err(|e| format!("Cannot open embedded mechanical design: {e}"))?;
        let extracted = linked
            .extract_mechanical_bodies(None)
            .map_err(|e| format!("Cannot extract embedded mechanical bodies: {e}"))?;
        let loaded = Arc::new(extracted);
        if self.bytes_entries.len() >= 32 {
            self.bytes_entries.clear();
        }
        self.bytes_entries.insert(key, Arc::clone(&loaded));
        Ok(loaded)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len() + self.bytes_entries.len()
    }
}

/// One linked SolidCraft `.sc` enclosure overlay attached to a single-board
/// PCB 3D request (`Job::Project`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProjectEnclosureLink {
    pub link_id: sparksmith_core::model::assembly_link::AssemblyLinkId,
    pub label: String,
    pub sc_path: std::path::PathBuf,
    pub design_path: std::path::PathBuf,
    pub default_opacity_milli: u16,
}

/// Enclosure overlay configuration for single-board PCB 3D (`Hidden | XRay | Solid`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ProjectEnclosureConfig {
    pub mode: model_scene::MechanicalDisplayMode,
    pub links: Vec<ProjectEnclosureLink>,
}

impl ProjectEnclosureConfig {
    /// Deterministic fingerprint included in [`ModelKey::Project`] so toggling
    /// `Hidden ↔ XRay ↔ Solid` or updating a linked `.sc` file triggers a fast
    /// repack without rebuilding board geometry.
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        if self.links.is_empty() || self.mode == model_scene::MechanicalDisplayMode::Hidden {
            return 0;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.mode.hash(&mut h);
        self.links.len().hash(&mut h);
        for link in &self.links {
            link.link_id.0.hash(&mut h);
            link.sc_path.hash(&mut h);
            link.design_path.hash(&mut h);
            link.default_opacity_milli.hash(&mut h);
            if let Ok(meta) = std::fs::metadata(&link.sc_path) {
                meta.len().hash(&mut h);
                if let Ok(t) = meta.modified()
                    && let Ok(d) = t.duration_since(std::time::UNIX_EPOCH)
                {
                    d.as_nanos().hash(&mut h);
                }
            }
        }
        let hash = h.finish();
        if hash == 0 { 1 } else { hash }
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
    /// Effective cylindrical bend regions for live rigid-flex 3D folding.
    pub effective_bends: Vec<sparksmith_assembly::FlexBendRegion>,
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
    /// Optional resolved SolidCraft `.sc` file path; when present and readable,
    /// its exact evaluated B-Rep meshes are loaded via the shared worker cache
    /// instead of falling back to an AABB box.
    pub design_path: Option<std::path::PathBuf>,
}

/// Display-only options for the live 3D Assembly Viewport (transform-only repack; zero board rebuild).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AssemblyDisplayOptions {
    pub explode_fraction: f32,
    pub mechanical_mode: model_scene::MechanicalDisplayMode,
    pub isolated_board: Option<String>,
    /// Hide `Boards & Components` layer without rebuilding cached board meshes.
    pub hide_boards: bool,
    /// Hide `Harnesses & Interconnects` layer without rebuilding cached board meshes.
    pub hide_harnesses: bool,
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

/// What a model was built from. Projects compare by shared identity plus
/// enclosure overlay fingerprint, so a draft-only edit never rebuilds the board
/// model, while toggling `Hidden ↔ XRay ↔ Solid` triggers a fast repack only.
#[derive(Clone, Debug)]
pub enum ModelKey {
    Project(Arc<Project>, u64),
    /// A package envelope preview, keyed by its content.
    Package(Vec<u8>),
    /// A live multi-board 3D assembly snapshot, keyed by its deterministic fingerprint.
    Assembly(u64),
}

impl PartialEq for ModelKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Project(a, fa), Self::Project(b, fb)) => Arc::ptr_eq(a, b) && fa == fb,
            (Self::Package(a), Self::Package(b)) => a == b,
            (Self::Assembly(a), Self::Assembly(b)) => a == b,
            _ => false,
        }
    }
}

impl ModelKey {
    pub fn project(project: Arc<Project>) -> Self {
        Self::Project(project, 0)
    }

    pub fn project_with_enclosure(project: Arc<Project>, enclosure_fingerprint: u64) -> Self {
        Self::Project(project, enclosure_fingerprint)
    }

    pub fn package(package: &PackageDefinition) -> Option<Self> {
        serde_json::to_vec(package).ok().map(Self::Package)
    }

    fn kind_slot(&self) -> usize {
        match self {
            Self::Project(_, _) => 0,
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
    /// A board, with its optional linked `.sc` enclosure overlay config and the
    /// flag that stops its build once a newer request replaces it.
    Project(u64, Arc<Project>, ProjectEnclosureConfig, Arc<AtomicBool>),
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
    /// Shared cache of loaded SolidCraft `.sc` mechanical designs across both
    /// single-board PCB 3D and multi-PCB Assembly 3D.
    mechanicals: MechanicalDesignCache,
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

/// Pick-ID base for linked mechanical enclosure bodies in single-board PCB 3D
/// (guaranteed disjoint from PCB `Source::pick_id` values).
const PCB_MECH_PICK_BASE: u64 = 1u64 << 55;

fn synthetic_box_face_table(
    lo: [f64; 3],
    hi: [f64; 3],
) -> (
    Arc<[String]>,
    Arc<[Option<sparksmith_solidcraft::mechanical_mesh::MechanicalFaceSurface>]>,
) {
    use sparksmith_solidcraft::mechanical_mesh::MechanicalFaceSurface::Plane;
    let cx = (lo[0] + hi[0]) * 0.5;
    let cy = (lo[1] + hi[1]) * 0.5;
    let cz = (lo[2] + hi[2]) * 0.5;
    let names = vec![
        "Top (+Z)".to_owned(),
        "Bottom (-Z)".to_owned(),
        "Right (+X)".to_owned(),
        "Left (-X)".to_owned(),
        "Back (+Y)".to_owned(),
        "Front (-Y)".to_owned(),
    ];
    let surfaces = vec![
        Some(Plane {
            origin_mm: [cx, cy, hi[2]],
            normal: [0.0, 0.0, 1.0],
        }),
        Some(Plane {
            origin_mm: [cx, cy, lo[2]],
            normal: [0.0, 0.0, -1.0],
        }),
        Some(Plane {
            origin_mm: [hi[0], cy, cz],
            normal: [1.0, 0.0, 0.0],
        }),
        Some(Plane {
            origin_mm: [lo[0], cy, cz],
            normal: [-1.0, 0.0, 0.0],
        }),
        Some(Plane {
            origin_mm: [cx, hi[1], cz],
            normal: [0.0, 1.0, 0.0],
        }),
        Some(Plane {
            origin_mm: [cx, lo[1], cz],
            normal: [0.0, -1.0, 0.0],
        }),
    ];
    (Arc::from(names), Arc::from(surfaces))
}

/// Build one job's display geometry and pick sources.
fn build(job: Job, kept: &mut Kept) -> (u64, BuiltGeometry) {
    match job {
        Job::Project(ticket, project, _enclosure, cancel) => {
            let started = std::time::Instant::now();
            // Fast path: if the exact `Arc<Project>` is already cached (e.g. toggling
            // enclosure `Hidden ↔ XRay ↔ Solid`), reuse its board geometry with ZERO rebuild!
            if let Some((prev_proj, prev_model)) = &kept.board
                && Arc::ptr_eq(prev_proj, &project)
            {
                let mut geometry = prev_model.geometry.clone();
                geometry.extend(kept.markings.decals(
                    &project,
                    &prev_model.geometry,
                    &prev_model.sources,
                ));
                let sources = prev_model.sources.clone();
                let stack = Stack::of(&project.stackup, project.fabrication.pad_finish)
                    .map_err(|e| e.to_string());
                return (ticket, stack.map(|stack| (geometry, sources, stack)));
            }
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
    AssemblyPickTable,
    MechanicalPickTable,
    AssemblyBuildStats,
);

fn hash_effective_bends(bends: &[sparksmith_assembly::FlexBendRegion]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bends.len().hash(&mut h);
    for b in bends {
        b.id.hash(&mut h);
        b.bend_line_id.hash(&mut h);
        b.axis_origin_nm[0].get().hash(&mut h);
        b.axis_origin_nm[1].get().hash(&mut h);
        b.axis_dir_mdeg.millidegrees().hash(&mut h);
        b.bend_radius_nm.get().hash(&mut h);
        b.bend_angle_mdeg.millidegrees().hash(&mut h);
    }
    h.finish()
}

/// Fold a single board-local `Geometry` smoothly through `bends` (in `order`),
/// preserving `g.item` pick ID so curved rigid-flex copper traces stay both
/// individually pickable and cross-board net-highlightable!
fn fold_geometry_for_bends(
    g: &mut sparksmith_solidcraft::scene::Geometry,
    bends: &[sparksmith_solidcraft::flex::PreparedBend],
    order: &[usize],
) {
    use sparksmith_solidcraft::flex::{FlatVertex, fold_point_and_normal, subdivide_for_bends};
    use sparksmith_solidcraft::geom::{Mesh, Vec3, Vec3Geom};

    if bends.is_empty() || g.mesh.triangles.is_empty() {
        return;
    }

    // Fast path: if all 4 XY corners lie strictly on the proximal rigid side (`s <= 0`)
    // of every bend, leave the shared `Arc<Mesh>` and `g.place` untouched.
    let corners_xy = [
        [g.min[0], g.min[1]],
        [g.max[0], g.min[1]],
        [g.min[0], g.max[1]],
        [g.max[0], g.max[1]],
    ];
    let touches_bend = bends.iter().any(|b| {
        corners_xy
            .iter()
            .any(|&[x, y]| b.signed_distance_xy(x, y) > 1e-6)
    });
    if !touches_bend {
        return;
    }

    let mesh = &g.mesh;
    let n_verts = mesh.positions.len();
    let has_normals = mesh.normals.len() == n_verts;
    let place = g.place;

    let mut positions: Vec<Vec3> = Vec::with_capacity(n_verts);
    let mut normals: Vec<Vec3> = Vec::with_capacity(n_verts);
    let mut triangles: Vec<[u32; 3]> = Vec::with_capacity(mesh.triangles.len());
    let mut sub_tris: Vec<[FlatVertex; 3]> = Vec::new();

    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];

    for &[ia_u, ib_u, ic_u] in &mesh.triangles {
        let (ia, ib, ic) = (ia_u as usize, ib_u as usize, ic_u as usize);
        if ia >= n_verts || ib >= n_verts || ic >= n_verts {
            continue;
        }
        let raw_pts = [mesh.positions[ia], mesh.positions[ib], mesh.positions[ic]];
        let pts = match place {
            Some(pl) => [
                pl.point(raw_pts[0]),
                pl.point(raw_pts[1]),
                pl.point(raw_pts[2]),
            ],
            None => raw_pts,
        };
        let face_n = {
            let e1 = pts[1] - pts[0];
            let e2 = pts[2] - pts[0];
            let c = e1.cross(e2);
            let l = (c.x * c.x + c.y * c.y + c.z * c.z).sqrt();
            if l > 1e-12 {
                [c.x / l, c.y / l, c.z / l]
            } else {
                [0.0, 0.0, 1.0]
            }
        };
        let idxs = [ia, ib, ic];
        let mut flat_tri = [FlatVertex {
            pos_mm: [0.0; 3],
            norm_zup: face_n,
        }; 3];
        for k in 0..3 {
            let norm = if has_normals {
                let raw_n = mesh.normals[idxs[k]];
                let v = match place {
                    Some(pl) => pl.vector(raw_n),
                    None => raw_n,
                };
                [v.x, v.y, v.z]
            } else {
                face_n
            };
            flat_tri[k] = FlatVertex {
                pos_mm: [pts[k].x, pts[k].y, pts[k].z],
                norm_zup: norm,
            };
        }

        sub_tris.clear();
        subdivide_for_bends(flat_tri, bends, 0, &mut sub_tris);

        for sub in &sub_tris {
            let base = positions.len() as u32;
            for vert in sub {
                let (fp, fnm) = fold_point_and_normal(vert.pos_mm, vert.norm_zup, bends, order);
                let nlen = (fnm[0] * fnm[0] + fnm[1] * fnm[1] + fnm[2] * fnm[2]).sqrt();
                let unit_n = if nlen > 1e-12 {
                    Vec3::new(fnm[0] / nlen, fnm[1] / nlen, fnm[2] / nlen)
                } else {
                    Vec3::Z
                };
                for axis in 0..3 {
                    lo[axis] = lo[axis].min(fp[axis]);
                    hi[axis] = hi[axis].max(fp[axis]);
                }
                positions.push(Vec3::new(fp[0], fp[1], fp[2]));
                normals.push(unit_n);
            }
            triangles.push([base, base + 1, base + 2]);
        }
    }

    if !triangles.is_empty() && lo[0].is_finite() {
        g.mesh = Arc::new(Mesh {
            positions,
            normals,
            triangles,
            ..Mesh::default()
        });
        g.place = None;
        g.min = lo;
        g.max = hi;
    }
}

/// Build or transform-only repack a live multi-board 3D assembly using `kept.assembly_boards`.
fn build_assembly(
    input: &AssemblySceneInput,
    cancel: Option<Arc<AtomicBool>>,
    kept: &mut Kept,
) -> Result<BuiltAssembly, String> {
    let mut stats = AssemblyBuildStats::default();
    let mut active_keys: Vec<BoardCacheKey> = Vec::with_capacity(input.boards.len());

    // 1. Ensure each board revision (+ bend configuration) is present in `kept.assembly_boards`.
    for board in &input.boards {
        let key = BoardCacheKey {
            board_slug: board.board_slug.clone(),
            revision_hash: board.revision_hash.clone(),
            bends_hash: hash_effective_bends(&board.effective_bends),
        };
        if kept.assembly_boards.contains_key(&key) {
            stats.boards_reused += 1;
        } else {
            let mut model = sparksmith_solidcraft::project::build_flat(
                &board.project,
                &kept.sources,
                cancel.clone(),
                Flat::Meshed,
            )
            .map_err(|e| format!("Board '{}' 3D build failed: {e}", board.id))?;
            let mut decals = kept
                .markings
                .decals(&board.project, &model.geometry, &model.sources);
            if !board.effective_bends.is_empty() {
                let prepared: Vec<sparksmith_solidcraft::flex::PreparedBend> = board
                    .effective_bends
                    .iter()
                    .filter_map(|b| {
                        let fb = sparksmith_solidcraft::flex::AssemblyFlexBend {
                            axis_origin_mm: [
                                b.axis_origin_nm[0].to_mm_f64(),
                                b.axis_origin_nm[1].to_mm_f64(),
                            ],
                            axis_dir_deg: b.axis_dir_mdeg.to_degrees_f64(),
                            bend_radius_mm: b.bend_radius_nm.to_mm_f64(),
                            bend_angle_deg: b.bend_angle_mdeg.to_degrees_f64(),
                        };
                        sparksmith_solidcraft::flex::PreparedBend::from_bend(&fb)
                    })
                    .collect();
                if !prepared.is_empty() {
                    let order =
                        sparksmith_solidcraft::flex::reverse_bend_dependency_order(&prepared);
                    for g in &mut model.geometry {
                        fold_geometry_for_bends(g, &prepared, &order);
                    }
                    for d in &mut decals {
                        fold_geometry_for_bends(d, &prepared, &order);
                    }
                }
            }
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
    let mut pick_table = AssemblyPickTable::default();
    let mut next_pick: u64 = 10_000;

    // Combine cached board geometry + decals per board with disjoint pick-ID ranges so every
    // copper trace, pad, via, fill, component body, and closed Net Tie stays individually pickable!
    let mut per_board_geoms: Vec<(
        Vec<sparksmith_solidcraft::scene::Geometry>,
        sparksmith_solidcraft::scene::Place,
        u64,
        u64,
        bool,
    )> = Vec::with_capacity(input.boards.len());
    for (board, key) in input.boards.iter().zip(&active_keys) {
        let Some(cached) = kept.assembly_boards.get(key) else {
            continue;
        };
        let board_pick_id = next_pick;
        next_pick = next_pick.saturating_add(1);
        pick_table.insert(
            board_pick_id,
            AssemblyPickTarget::BoardSubstrate {
                board_id: board.id.clone(),
            },
        );

        let max_local_pick = cached
            .model
            .sources
            .iter()
            .map(|s| s.pick_id)
            .chain(cached.model.geometry.iter().filter_map(|g| g.item))
            .chain(cached.decals.iter().filter_map(|d| d.item))
            .max()
            .unwrap_or(0);
        let pick_offset = next_pick;
        next_pick = next_pick.saturating_add(max_local_pick).saturating_add(16);

        let mut net_name_by_id: std::collections::HashMap<Id, String> =
            std::collections::HashMap::with_capacity(board.project.nets.len());
        for net in &board.project.nets {
            net_name_by_id.insert(net.id, net.name.clone());
            pick_table.register_board_net_name(&board.id, net.id, net.name.clone());
        }

        let mut registered_sources = std::collections::HashSet::new();
        for src in &cached.model.sources {
            let global_pick = pick_offset.saturating_add(src.pick_id);
            registered_sources.insert(global_pick);
            pick_table.insert(
                global_pick,
                AssemblyPickTarget::BoardBody {
                    board_id: board.id.clone(),
                    source: src.clone(),
                },
            );
            if let Some(net_id) = src.net
                && let Some(net_name) = net_name_by_id.get(&net_id)
            {
                pick_table.index_board_net_pick(&board.id, net_name, global_pick);
            }
            if let Some(tie) = &src.tie {
                for net_id in &tie.nets {
                    if let Some(net_name) = net_name_by_id.get(net_id) {
                        pick_table.index_board_net_pick(&board.id, net_name, global_pick);
                    }
                }
            }
        }
        // Any geometry item lacking a Source entry still maps cleanly to the board.
        for g in cached.model.geometry.iter().chain(cached.decals.iter()) {
            if let Some(local_id) = g.item {
                let global_pick = pick_offset.saturating_add(local_id);
                if registered_sources.insert(global_pick) {
                    pick_table.insert(
                        global_pick,
                        AssemblyPickTarget::BoardSubstrate {
                            board_id: board.id.clone(),
                        },
                    );
                }
            }
        }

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
        per_board_geoms.push((combined, place, board_pick_id, pick_offset, dimmed));
    }

    let board_slices: Vec<model_scene::AssemblyBoardSlice<'_>> = per_board_geoms
        .iter()
        .map(
            |(geom, place, board_pick_id, pick_offset, dimmed)| model_scene::AssemblyBoardSlice {
                geometry: geom.as_slice(),
                place: *place,
                board_pick_id: *board_pick_id,
                pick_offset: *pick_offset,
                dimmed: *dimmed,
            },
        )
        .collect();

    // Interconnects: every per-conductor mesh part (FFC pin copper trace / gold contact,
    // harness wire, DirectMate pin contact proxy) gets its own distinct pick ID!
    let mut ic_slices: Vec<model_scene::AssemblyInterconnectSlice<'_>> =
        Vec::with_capacity(input.interconnects.len());
    for (ic_id, part) in &input.interconnects {
        let pick_id = next_pick;
        next_pick = next_pick.saturating_add(1);
        if let Some(conductor) = &part.conductor {
            pick_table.insert(
                pick_id,
                AssemblyPickTarget::InterconnectConductor {
                    connection_id: ic_id.clone(),
                    conductor: conductor.clone(),
                },
            );
        } else {
            pick_table.insert(
                pick_id,
                AssemblyPickTarget::InterconnectBody {
                    connection_id: ic_id.clone(),
                },
            );
        }
        ic_slices.push(model_scene::AssemblyInterconnectSlice {
            part,
            pick_id,
            place: None,
        });
    }

    // Linked mechanical shells: real `.sc` meshes via shared `kept.mechanicals` cache,
    // falling back to synthesized AABB box only when `.sc` is absent/unreadable.
    let mut mechanical_pick_table = MechanicalPickTable::default();
    let mut mech_meshes: Vec<(
        Arc<sparksmith_solidcraft::geom::Mesh>,
        sparksmith_solidcraft::scene::Place,
        u64,
        f32,
    )> = Vec::with_capacity(input.mechanicals.len());
    for mech in &input.mechanicals {
        let explode_offset = [
            mech.explode_axis[0] * mech.explode_distance_mm * explode,
            mech.explode_axis[1] * mech.explode_distance_mm * explode,
            mech.explode_axis[2] * mech.explode_distance_mm * explode,
        ];
        if let Some(explicit) = &mech.mesh {
            let pick_id = next_pick;
            next_pick = next_pick.saturating_add(1);
            pick_table.insert(
                pick_id,
                AssemblyPickTarget::Mechanical {
                    id: mech.id.clone(),
                },
            );
            mechanical_pick_table.insert(
                pick_id,
                MechanicalPickEntry {
                    owner: MechanicalOwner::AssemblyMechanical {
                        mechanical_id: mech.id.clone(),
                        sc_path: mech.design_path.clone(),
                    },
                    body_name: mech.id.clone(),
                    face_names: Arc::from(Vec::new()),
                    face_surfaces: Arc::from(Vec::new()),
                    to_scene: mech.transform,
                    explode_offset_mm: explode_offset,
                },
            );
            let place = model_scene::transform3_to_place(&mech.transform, explode_offset);
            mech_meshes.push((Arc::clone(explicit), place, pick_id, mech.default_opacity));
            continue;
        }
        if let Some(sc_path) = &mech.design_path
            && let Ok(loaded) = kept.mechanicals.load(sc_path, None)
            && !loaded.bodies.is_empty()
        {
            for body in &loaded.bodies {
                let pick_id = next_pick;
                next_pick = next_pick.saturating_add(1);
                let to_scene = mech.transform.then(&body.to_world);
                let place = model_scene::transform3_to_place(&to_scene, explode_offset);
                pick_table.insert(
                    pick_id,
                    AssemblyPickTarget::Mechanical {
                        id: mech.id.clone(),
                    },
                );
                mechanical_pick_table.insert(
                    pick_id,
                    MechanicalPickEntry {
                        owner: MechanicalOwner::AssemblyMechanical {
                            mechanical_id: mech.id.clone(),
                            sc_path: Some(sc_path.clone()),
                        },
                        body_name: body.body_name.clone(),
                        face_names: Arc::clone(&body.face_names),
                        face_surfaces: Arc::clone(&body.face_surfaces),
                        to_scene,
                        explode_offset_mm: explode_offset,
                    },
                );
                mech_meshes.push((Arc::clone(&body.mesh), place, pick_id, mech.default_opacity));
            }
            continue;
        }
        if let Some((lo, hi)) = mech.inner_bounds_mm {
            let mesh = model_scene::build_box_mesh(lo, hi);
            let pick_id = next_pick;
            next_pick = next_pick.saturating_add(1);
            let (face_names, face_surfaces) = synthetic_box_face_table(lo, hi);
            pick_table.insert(
                pick_id,
                AssemblyPickTarget::Mechanical {
                    id: mech.id.clone(),
                },
            );
            mechanical_pick_table.insert(
                pick_id,
                MechanicalPickEntry {
                    owner: MechanicalOwner::AssemblyMechanical {
                        mechanical_id: mech.id.clone(),
                        sc_path: mech.design_path.clone(),
                    },
                    body_name: mech.id.clone(),
                    face_names,
                    face_surfaces,
                    to_scene: mech.transform,
                    explode_offset_mm: explode_offset,
                },
            );
            let place = model_scene::transform3_to_place(&mech.transform, explode_offset);
            mech_meshes.push((mesh, place, pick_id, mech.default_opacity));
        }
    }
    let mech_slices: Vec<model_scene::AssemblyMechanicalSlice<'_>> = mech_meshes
        .iter()
        .map(
            |(mesh, place, pick_id, default_opacity)| model_scene::AssemblyMechanicalSlice {
                mesh,
                place: *place,
                pick_id: *pick_id,
                default_opacity: *default_opacity,
                mode: input.display.mechanical_mode,
            },
        )
        .collect();

    let active_boards: &[model_scene::AssemblyBoardSlice<'_>] = if input.display.hide_boards {
        &[]
    } else {
        &board_slices
    };
    let active_ics: &[model_scene::AssemblyInterconnectSlice<'_>] = if input.display.hide_harnesses
    {
        &[]
    } else {
        &ic_slices
    };

    // Reuse per-board packed cache when single-board or shared `assembly_packed` across frames.
    if let Some(first_key) = active_keys.first()
        && active_keys.len() == 1
        && let Some(kb) = kept.assembly_boards.get_mut(first_key)
    {
        let scene = model_scene::compose_assembly_scene(
            active_boards,
            active_ics,
            &mech_slices,
            &mut kb.packed,
        )?;
        return Ok((scene, pick_table, mechanical_pick_table, stats));
    }
    let scene = model_scene::compose_assembly_scene(
        active_boards,
        active_ics,
        &mech_slices,
        &mut kept.assembly_packed,
    )?;
    Ok((scene, pick_table, mechanical_pick_table, stats))
}

type PreparedEnclosureMesh = (
    Arc<sparksmith_solidcraft::geom::Mesh>,
    sparksmith_solidcraft::scene::Place,
    u64,
    f32,
);

/// Build the single-board PCB 3D linked `.sc` enclosure shells + pick table
/// using the shared `kept.mechanicals` cache.
fn prepare_project_enclosure(
    config: &ProjectEnclosureConfig,
    kept: &mut Kept,
) -> (Vec<PreparedEnclosureMesh>, MechanicalPickTable) {
    let mut table = MechanicalPickTable::default();
    let mut shells = Vec::new();
    if config.mode == model_scene::MechanicalDisplayMode::Hidden || config.links.is_empty() {
        return (shells, table);
    }
    let mut next_pick = PCB_MECH_PICK_BASE;
    for link in &config.links {
        let Ok(loaded) = kept
            .mechanicals
            .load(&link.sc_path, Some(&link.design_path))
        else {
            continue;
        };
        let default_opacity = (f32::from(link.default_opacity_milli) / 1000.0).clamp(0.05, 1.0);
        for body in &loaded.bodies {
            let pick_id = next_pick;
            next_pick = next_pick.saturating_add(1);
            let place = model_scene::transform3_to_place(&body.to_world, [0.0; 3]);
            table.insert(
                pick_id,
                MechanicalPickEntry {
                    owner: MechanicalOwner::PcbAssemblyLink {
                        link_id: link.link_id,
                        label: link.label.clone(),
                        sc_path: link.sc_path.clone(),
                        design_path: link.design_path.clone(),
                    },
                    body_name: body.body_name.clone(),
                    face_names: Arc::clone(&body.face_names),
                    face_surfaces: Arc::clone(&body.face_surfaces),
                    to_scene: body.to_world,
                    explode_offset_mm: [0.0; 3],
                },
            );
            shells.push((Arc::clone(&body.mesh), place, pick_id, default_opacity));
        }
    }
    (shells, table)
}

struct Built {
    ticket: u64,
    result: Result<(ModelScene, Vec<Source>), String>,
    assembly_pick_table: AssemblyPickTable,
    mechanical_pick_table: MechanicalPickTable,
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
                let project_enclosure = match &job {
                    Job::Project(_, _, enclosure, _) => Some(enclosure.clone()),
                    _ => None,
                };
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
                            Ok((scene, pick_table, mech_table, stats)) => (
                                Ok((scene, Vec::new())),
                                pick_table,
                                mech_table,
                                stats,
                                started,
                            ),
                            Err(err) => (
                                Err(err),
                                AssemblyPickTable::default(),
                                MechanicalPickTable::default(),
                                AssemblyBuildStats::default(),
                                started,
                            ),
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
                    let (enclosure_shells, mech_table) = match &project_enclosure {
                        Some(cfg) if result.is_ok() => prepare_project_enclosure(cfg, &mut kept),
                        _ => (Vec::new(), MechanicalPickTable::default()),
                    };
                    let enclosure_mode = project_enclosure
                        .as_ref()
                        .map_or(model_scene::MechanicalDisplayMode::Hidden, |c| c.mode);
                    let mech_slices: Vec<model_scene::AssemblyMechanicalSlice<'_>> =
                        enclosure_shells
                            .iter()
                            .map(|(mesh, place, pick_id, default_opacity)| {
                                model_scene::AssemblyMechanicalSlice {
                                    mesh,
                                    place: *place,
                                    pick_id: *pick_id,
                                    default_opacity: *default_opacity,
                                    mode: enclosure_mode,
                                }
                            })
                            .collect();
                    let result = result.and_then(|(geometry, sources, stack)| {
                        let scene = if board {
                            model_scene::build_with_shells(
                                geometry,
                                &mech_slices,
                                &stack,
                                &mut kept.packed,
                            )
                        } else {
                            model_scene::build(geometry, &stack)
                        };
                        scene.map(|scene| (scene, sources))
                    });
                    Some((
                        result,
                        AssemblyPickTable::default(),
                        mech_table,
                        AssemblyBuildStats::default(),
                        started,
                    ))
                }));
                let (result, assembly_pick_table, mechanical_pick_table, assembly_stats, started) =
                    match made {
                        Ok(Some(made)) => made,
                        Ok(None) => continue,
                        Err(_) => {
                            kept = Kept::default();
                            (
                                Err("The 3D model could not be built (internal error)".to_owned()),
                                AssemblyPickTable::default(),
                                MechanicalPickTable::default(),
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
                        assembly_pick_table,
                        mechanical_pick_table,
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
        ProjectEnclosureConfig::default(),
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
    /// Hierarchical mapping from pick IDs in the active live Assembly 3D scene
    /// to board copper/component bodies, per-conductor interconnects, and shells.
    assembly_pick_table: AssemblyPickTable,
    /// Shared pick-ID → B-Rep face table for rendered SolidCraft `.sc` mechanical
    /// shells across both single-board PCB 3D and multi-PCB Assembly 3D.
    mechanical_pick_table: MechanicalPickTable,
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
            assembly_pick_table: AssemblyPickTable::default(),
            mechanical_pick_table: MechanicalPickTable::default(),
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
        self.assembly_pick_table.clear();
        self.mechanical_pick_table.clear();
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
            (ModelKey::Project(project, _), _) => Job::Project(
                ticket,
                Arc::clone(project),
                ProjectEnclosureConfig::default(),
                Arc::clone(&cancel),
            ),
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

    /// Ask for a single-board PCB 3D model with optional linked `.sc` enclosure
    /// overlay (`Hidden | XRay | Solid`). Toggling the enclosure mode reuses
    /// the worker's cached board model and cached `.sc` meshes with zero rebuilds.
    pub fn request_project(&mut self, project: Arc<Project>, enclosure: ProjectEnclosureConfig) {
        let key = ModelKey::Project(Arc::clone(&project), enclosure.fingerprint());
        if self.key.as_ref() == Some(&key) {
            return;
        }
        let Some(ticket) = self.ticket.checked_add(1) else {
            self.status = Status::Failed("model request identity exhausted".into());
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let job = Job::Project(ticket, project, enclosure, Arc::clone(&cancel));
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

    /// Resolve a 3D viewport pick ID in the active live Assembly scene to its top-level member.
    pub fn assembly_member(&self, pick_id: u64) -> Option<AssemblyMemberRef> {
        self.assembly_pick_table.member_of(pick_id)
    }

    /// Access the active multi-board Assembly pick table (for Measure / inspector tools).
    pub fn assembly_pick_table(&self) -> &AssemblyPickTable {
        &self.assembly_pick_table
    }

    /// Resolve a viewport [`crate::viewport::surface::SurfaceHit`] on a rendered
    /// SolidCraft `.sc` mechanical shell (in either single-board PCB 3D or
    /// multi-PCB Assembly 3D) into its persistent body/face name, analytic
    /// surface, `.sc`-frame pick point, and unexploded scene normal.
    pub fn mechanical_face_at(
        &self,
        hit: &crate::viewport::surface::SurfaceHit,
    ) -> Option<MechanicalFacePick> {
        self.mechanical_pick_table.face_at(hit)
    }

    /// Whether the active 3D scene currently contains any rendered mechanical shell.
    #[cfg(test)]
    pub fn has_mechanical_shells(&self) -> bool {
        !self.mechanical_pick_table.is_empty()
    }

    /// Resolve a 3D viewport pick ID in the active live Assembly scene to its full
    /// hierarchical target (board body + `Source`, per-conductor interconnect, or shell).
    #[cfg(test)]
    pub fn assembly_pick_target(&self, pick_id: u64) -> Option<&AssemblyPickTarget> {
        self.assembly_pick_table.get(pick_id)
    }

    /// Resolve a clicked 3D pick ID to its [`sparksmith_assembly::CrossBoardNet`] index.
    pub fn resolve_assembly_cross_net(
        &self,
        pick_id: u64,
        graph: &sparksmith_assembly::CrossBoardNetGraph,
    ) -> Option<usize> {
        self.assembly_pick_table
            .resolve_cross_board_net(pick_id, graph)
    }

    /// Pick IDs belonging to `member` in the active live Assembly scene.
    pub fn assembly_pick_ids_for(&self, member: &AssemblyMemberRef) -> Vec<u64> {
        self.assembly_pick_table.pick_ids_for_member(member)
    }

    /// Highlight one selected member in the live Assembly 3D scene without rebuilding geometry.
    pub fn highlight_assembly_member(&mut self, selected: Option<&AssemblyMemberRef>) {
        let ids = selected
            .map(|m| self.assembly_pick_ids_for(m))
            .unwrap_or_default();
        self.viewport
            .highlight_selected_grouped(ids.clone(), ids, Vec::new());
        self.viewport.set_follow_net(false);
        self.viewport.set_focus(Vec::new());
    }

    /// Highlight every copper trace, pad, via, fill, and closed Net Tie bridge across
    /// all boards PLUS every matching per-pin FFC copper trace/gold contact, discrete
    /// harness wire, and DirectMate contact proxy belonging to `graph.nets[cross_net_idx]`,
    /// optionally enabling Follow-the-Net X-ray fade!
    pub fn highlight_assembly_net(
        &mut self,
        graph: &sparksmith_assembly::CrossBoardNetGraph,
        cross_net_idx: usize,
        clicked_pick_id: Option<u64>,
        follow_net: bool,
    ) -> Vec<u64> {
        let Some(cross_net) = graph.nets.get(cross_net_idx) else {
            self.viewport
                .highlight_selected_grouped(Vec::new(), Vec::new(), Vec::new());
            self.viewport.set_follow_net(false);
            self.viewport.set_focus(Vec::new());
            return Vec::new();
        };
        let ids = self
            .assembly_pick_table
            .collect_cross_board_net_picks(cross_net);
        let selected = clicked_pick_id
            .filter(|id| ids.contains(id))
            .map(|id| vec![id])
            .unwrap_or_default();
        self.viewport
            .highlight_selected_grouped(ids.clone(), selected, Vec::new());
        self.viewport.set_follow_net(follow_net);
        self.viewport
            .set_focus(if follow_net { ids.clone() } else { Vec::new() });
        ids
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
                    self.assembly_pick_table = built.assembly_pick_table;
                    self.mechanical_pick_table = built.mechanical_pick_table;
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
        let key = ModelKey::project(Arc::clone(engine.project_arc()));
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
        assert_eq!(key, ModelKey::project(Arc::clone(engine.project_arc())));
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
        assert_ne!(key, ModelKey::project(Arc::clone(engine.project_arc())));
        engine.undo()?;
        assert_eq!(key, ModelKey::project(Arc::clone(engine.project_arc())));
        Ok(())
    }

    #[test]
    fn stale_models_stay_up_only_for_their_own_kind() -> Result<(), Box<dyn std::error::Error>> {
        let project = ModelKey::project(Arc::new(Engine::demo()?.project().clone()));
        let newer = ModelKey::project(Arc::new(Engine::demo()?.project().clone()));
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
        let first = ModelKey::project(Arc::new(Engine::demo()?.project().clone()));
        let edited = ModelKey::project(Arc::new(Engine::demo()?.project().clone()));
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
        worker.sender.send(Job::Project(
            1,
            Arc::new(project),
            ProjectEnclosureConfig::default(),
            flag(),
        ))?;
        let first = wait(1)?.result?;
        worker.sender.send(Job::Project(
            2,
            Arc::new(edited.clone()),
            ProjectEnclosureConfig::default(),
            flag(),
        ))?;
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
            build(
                Job::Project(
                    0,
                    Arc::clone(board),
                    ProjectEnclosureConfig::default(),
                    flag(),
                ),
                &mut kept,
            )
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
            build(
                Job::Project(
                    0,
                    Arc::clone(board),
                    ProjectEnclosureConfig::default(),
                    flag(),
                ),
                kept,
            )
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
            let job = Job::Project(
                0,
                Arc::clone(project),
                ProjectEnclosureConfig::default(),
                Arc::new(AtomicBool::new(false)),
            );
            let (_, built) = build(job, &mut Kept::default());
            let (geometry, sources, stack) = built?;
            Ok(Built {
                ticket: 0,
                result: Ok((model_scene::build(geometry, &stack)?, sources)),
                assembly_pick_table: AssemblyPickTable::default(),
                mechanical_pick_table: MechanicalPickTable::default(),
                assembly_stats: AssemblyBuildStats::default(),
            })
        };
        let key = |project: &Arc<Project>| ModelKey::project(Arc::clone(project));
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
        worker.sender.send(Job::Project(
            2,
            project,
            ProjectEnclosureConfig::default(),
            Arc::new(AtomicBool::new(false)),
        ))?;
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
            worker.sender.send(Job::Project(
                ticket,
                Arc::new(board.clone()),
                ProjectEnclosureConfig::default(),
                flag(),
            ))?;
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
            ProjectEnclosureConfig::default(),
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
        let demo = ModelKey::project(Arc::new(Engine::demo()?.project().clone()));
        show(&mut scene, &demo)?;
        let framed = scene.viewport.camera();
        // The person looks somewhere far off the demo board.
        let mut away = framed;
        away.target.x += 500.0;
        away.distance *= 0.1;
        scene.viewport.set_camera(away);
        scene.document_opened();
        let opened = Engine::showcase()?;
        let opened_key = ModelKey::project(Arc::clone(opened.project_arc()));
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
        show(&mut scene, &ModelKey::project(Arc::new(edited)))?;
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
            &ModelKey::project(Arc::clone(demo.project_arc())),
        )?;
        // An edit of the previous project: its model is in the making.
        let mut edited = demo.project().clone();
        edited.placements[0].position.x_nm = edited.placements[0]
            .position
            .x_nm
            .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(1.0)?)?;
        let edited = ModelKey::project(Arc::new(edited));
        scene.request(edited.clone(), None, || Ok(None));
        assert_eq!(scene.display(&edited), Display::Stale);
        scene.document_opened();
        let opened = Engine::showcase()?;
        let key = ModelKey::project(Arc::clone(opened.project_arc()));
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
            let demo = ModelKey::project(Arc::new(Engine::demo()?.project().clone()));
            show(&mut scene, &demo)?;
            scene.viewport.take_published();
            let key = ModelKey::project(Arc::clone(engine.project_arc()));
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
                        effective_bends: Vec::new(),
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
                        effective_bends: Vec::new(),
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
                    design_path: None,
                }],
                display: AssemblyDisplayOptions {
                    explode_fraction: explode,
                    mechanical_mode: if xray {
                        model_scene::MechanicalDisplayMode::XRay
                    } else {
                        model_scene::MechanicalDisplayMode::Solid
                    },
                    isolated_board: None,
                    hide_boards: false,
                    hide_harnesses: false,
                },
            };

        // 1. Cold build: both boards built and cached.
        let (scene1, picks1, _mech1, stats1) =
            build_assembly(&make_input(1, 10.0, "rev-d-1", 0.0, true), None, &mut kept)?;
        assert_eq!(stats1.boards_rebuilt, 2);
        assert_eq!(stats1.boards_reused, 0);
        assert!(!stats1.transform_only_repack);
        assert!(!scene1.stream.trans.is_empty(), "translucent shell present");
        assert!(
            picks1
                .iter()
                .any(|(_, t)| t.member() == AssemblyMemberRef::Board("main".into()))
        );
        assert!(
            picks1
                .iter()
                .any(|(_, t)| t.member() == AssemblyMemberRef::Mechanical("case".into()))
        );

        // 2. Gizmo drag + explode slider + X-Ray: ZERO board rebuilds (transform-only repack).
        let (scene2, _, _, stats2) =
            build_assembly(&make_input(2, 14.5, "rev-d-1", 0.5, true), None, &mut kept)?;
        assert_eq!(stats2.boards_rebuilt, 0);
        assert_eq!(stats2.boards_reused, 2);
        assert!(stats2.transform_only_repack);
        assert!(scene2.bounds.max.z > scene1.bounds.max.z);

        // 3. Daughter board revision hash changes: ONLY daughter rebuilds; main stays cached.
        let (_, _, _, stats3) =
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

    #[test]
    fn highlight_assembly_net_collects_board_a_net_tie_single_ffc_pin_and_bridged_board_b_copper()
    -> Fallible<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());

        // Board A: rename existing valid demo nets so tracks sit on "SPI_MOSI",
        // "SPI_MOSI_TIE" (joined by intra-board Net Tie!), and unrelated "I2C_SDA".
        let mut proj_a = Engine::demo()?.project().clone();
        if proj_a.nets.len() < 3 {
            return Err("demo project expected at least 3 nets".into());
        }
        proj_a.nets[0].name = "SPI_MOSI".into();
        proj_a.nets[1].name = "SPI_MOSI_TIE".into();
        proj_a.nets[2].name = "I2C_SDA".into();
        let net_a1 = proj_a.nets[0].id;
        let net_a2 = proj_a.nets[1].id;
        let net_other = proj_a.nets[2].id;
        let add_track = |proj: &mut Project, net: Id, y_mm: f64| -> Fallible<()> {
            let id = proj.allocate()?;
            proj.tracks.push(sparksmith_core::Track {
                id,
                net,
                start: sparksmith_core::units::PointNm::from_mm_f64_rounded([4.0, y_mm])?,
                end: sparksmith_core::units::PointNm::from_mm_f64_rounded([16.0, y_mm])?,
                width_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.3)?,
                layer: sparksmith_core::CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            });
            Ok(())
        };
        add_track(&mut proj_a, net_a1, 4.0)?;
        add_track(&mut proj_a, net_a2, 6.0)?;
        add_track(&mut proj_a, net_other, 10.0)?;

        // Board B: track on "LCD_DIN" (bridged via cross-board NetBridge!) + unrelated "CLK".
        let mut proj_b = Engine::demo()?.project().clone();
        if proj_b.nets.len() < 2 {
            return Err("demo project expected at least 2 nets".into());
        }
        proj_b.nets[0].name = "LCD_DIN".into();
        proj_b.nets[1].name = "CLK".into();
        let net_b1 = proj_b.nets[0].id;
        let net_b_other = proj_b.nets[1].id;
        add_track(&mut proj_b, net_b1, 5.0)?;
        add_track(&mut proj_b, net_b_other, 9.0)?;

        // FFC ribbon with translucent Kapton + pin 1 conductor (on our net) + pin 2 sibling conductor!
        let ffc_kapton = sparksmith_assembly::AssemblyMeshPart {
            name: "ffc1_kapton".into(),
            material: sparksmith_assembly::AssemblyMaterialKind::KaptonPolyimide,
            conductor: None,
            positions_mm: vec![
                [0.0, 0.0, 4.0],
                [12.0, 0.0, 4.0],
                [12.0, 4.0, 4.0],
                [0.0, 4.0, 4.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        };
        let cond_pin1 = sparksmith_assembly::AssemblyConductorRef {
            connection_id: "ffc1".into(),
            pin_a: 1,
            pin_b: 1,
            wire_id: None,
        };
        let cond_pin2 = sparksmith_assembly::AssemblyConductorRef {
            connection_id: "ffc1".into(),
            pin_a: 2,
            pin_b: 2,
            wire_id: None,
        };
        let ffc_pin1 = sparksmith_assembly::AssemblyMeshPart {
            name: "ffc1_pin1_cu".into(),
            material: sparksmith_assembly::AssemblyMaterialKind::CopperTrace,
            conductor: Some(cond_pin1.clone()),
            positions_mm: vec![
                [0.0, 0.5, 4.05],
                [12.0, 0.5, 4.05],
                [12.0, 0.8, 4.05],
                [0.0, 0.8, 4.05],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        };
        let ffc_pin2 = sparksmith_assembly::AssemblyMeshPart {
            name: "ffc1_pin2_cu".into(),
            material: sparksmith_assembly::AssemblyMaterialKind::CopperTrace,
            conductor: Some(cond_pin2.clone()),
            positions_mm: vec![
                [0.0, 1.5, 4.05],
                [12.0, 1.5, 4.05],
                [12.0, 1.8, 4.05],
                [0.0, 1.8, 4.05],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        };

        let input = AssemblySceneInput {
            fingerprint: 777,
            boards: vec![
                AssemblyBoardInput {
                    id: "board_a".into(),
                    board_slug: "board_a".into(),
                    revision_hash: "rev-a".into(),
                    project: Arc::new(proj_a),
                    transform: sparksmith_core::geometry::Transform3::IDENTITY,
                    explode_axis: [0.0, 0.0, 1.0],
                    explode_distance_mm: 0.0,
                    effective_bends: Vec::new(),
                },
                AssemblyBoardInput {
                    id: "board_b".into(),
                    board_slug: "board_b".into(),
                    revision_hash: "rev-b".into(),
                    project: Arc::new(proj_b),
                    transform: sparksmith_core::geometry::Transform3::translation([0.0, 0.0, 10.0]),
                    explode_axis: [0.0, 0.0, 1.0],
                    explode_distance_mm: 20.0,
                    effective_bends: Vec::new(),
                },
            ],
            interconnects: vec![
                ("ffc1".into(), ffc_kapton),
                ("ffc1".into(), ffc_pin1),
                ("ffc1".into(), ffc_pin2),
            ],
            mechanicals: Vec::new(),
            display: AssemblyDisplayOptions::default(),
        };

        let mut kept = Kept::default();
        let (scene, pick_table, _, _) = build_assembly(&input, None, &mut kept)?;

        let graph = sparksmith_assembly::CrossBoardNetGraph {
            nets: vec![sparksmith_assembly::CrossBoardNet {
                canonical_name: "SPI_MOSI".into(),
                members: vec![
                    sparksmith_assembly::BoardNetMember {
                        board_id: "board_a".into(),
                        net_name: "SPI_MOSI".into(),
                        domain: sparksmith_assembly::NetDomain::Signal,
                    },
                    sparksmith_assembly::BoardNetMember {
                        board_id: "board_a".into(),
                        net_name: "SPI_MOSI_TIE".into(),
                        domain: sparksmith_assembly::NetDomain::Signal,
                    },
                    sparksmith_assembly::BoardNetMember {
                        board_id: "board_b".into(),
                        net_name: "LCD_DIN".into(),
                        domain: sparksmith_assembly::NetDomain::Signal,
                    },
                ],
                via_interconnects: vec!["ffc1".into()],
                conductors: vec![cond_pin1.clone()],
                intra_board_ties: vec![sparksmith_assembly::IntraBoardTieEdge {
                    board_id: "board_a".into(),
                    designator: "NT1".into(),
                    net_a: "SPI_MOSI".into(),
                    net_b: "SPI_MOSI_TIE".into(),
                }],
                net_bridges: vec!["br_mosi".into()],
            }],
        };

        let mut ctrl = SceneController::new(
            egui::Context::default(),
            crate::viewport::Viewport::detached(),
        );
        ctrl.viewport.set_model(scene);
        ctrl.assembly_pick_table = pick_table;

        let board_a_mosi = ctrl
            .assembly_pick_table
            .pick_ids_for_board_net("board_a", "SPI_MOSI")
            .to_vec();
        let board_a_tie = ctrl
            .assembly_pick_table
            .pick_ids_for_board_net("board_a", "SPI_MOSI_TIE")
            .to_vec();
        let board_a_other = ctrl
            .assembly_pick_table
            .pick_ids_for_board_net("board_a", "I2C_SDA")
            .to_vec();
        let board_b_din = ctrl
            .assembly_pick_table
            .pick_ids_for_board_net("board_b", "LCD_DIN")
            .to_vec();
        let board_b_other = ctrl
            .assembly_pick_table
            .pick_ids_for_board_net("board_b", "CLK")
            .to_vec();
        let pin1_picks = ctrl
            .assembly_pick_table
            .pick_ids_for_conductor(&cond_pin1)
            .to_vec();
        let pin2_picks = ctrl
            .assembly_pick_table
            .pick_ids_for_conductor(&cond_pin2)
            .to_vec();

        assert!(!board_a_mosi.is_empty());
        assert!(!board_a_tie.is_empty());
        assert!(!board_a_other.is_empty());
        assert!(!board_b_din.is_empty());
        assert!(!board_b_other.is_empty());
        assert_eq!(pin1_picks.len(), 1);
        assert_eq!(pin2_picks.len(), 1);
        assert_ne!(pin1_picks[0], pin2_picks[0]);

        // Clicking FFC pin 1 resolves to cross-board net 0; clicking sibling pin 2 does NOT.
        assert!(matches!(
            ctrl.assembly_pick_target(pin1_picks[0]),
            Some(AssemblyPickTarget::InterconnectConductor { .. })
        ));
        assert_eq!(
            ctrl.resolve_assembly_cross_net(pin1_picks[0], &graph),
            Some(0)
        );
        assert_eq!(ctrl.resolve_assembly_cross_net(pin2_picks[0], &graph), None);
        assert_eq!(
            ctrl.resolve_assembly_cross_net(board_a_mosi[0], &graph),
            Some(0)
        );

        let highlighted = ctrl.highlight_assembly_net(&graph, 0, Some(pin1_picks[0]), true);
        for &id in &board_a_mosi {
            assert!(highlighted.contains(&id), "missing Board A SPI_MOSI pick");
        }
        for &id in &board_a_tie {
            assert!(
                highlighted.contains(&id),
                "missing Board A intra-board Net Tie pick"
            );
        }
        assert!(
            highlighted.contains(&pin1_picks[0]),
            "missing FFC pin 1 copper trace pick"
        );
        assert!(
            !highlighted.contains(&pin2_picks[0]),
            "sibling FFC pin 2 must NOT be highlighted!"
        );
        for &id in &board_b_din {
            assert!(
                highlighted.contains(&id),
                "missing Board B NetBridge LCD_DIN pick"
            );
        }
        for &id in &board_a_other {
            assert!(!highlighted.contains(&id), "unrelated Board A net leaked");
        }
        for &id in &board_b_other {
            assert!(!highlighted.contains(&id), "unrelated Board B net leaked");
        }
        assert!(
            ctrl.viewport.following(),
            "Follow-the-Net X-ray must activate when follow_net=true"
        );
        assert_eq!(ctrl.viewport.highlighted(), highlighted.as_slice());
        Ok(())
    }

    #[test]
    fn live_rigid_flex_folding_bends_board_geometry_and_preserves_pick_ids() -> Fallible<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut proj = Engine::demo()?.project().clone();
        let first_net = proj.nets.first_mut().ok_or("demo project net")?;
        first_net.name = "FLEX_SIG".into();
        let net_id = first_net.id;
        let tid = proj.allocate()?;
        proj.tracks.push(sparksmith_core::Track {
            id: tid,
            net: net_id,
            start: sparksmith_core::units::PointNm::from_mm_f64_rounded([5.0, 10.0])?,
            end: sparksmith_core::units::PointNm::from_mm_f64_rounded([30.0, 10.0])?,
            width_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.4)?,
            layer: sparksmith_core::CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });

        let proj_arc = Arc::new(proj);
        let flat_input = AssemblySceneInput {
            fingerprint: 1,
            boards: vec![AssemblyBoardInput {
                id: "flex".into(),
                board_slug: "flex".into(),
                revision_hash: "rev-1".into(),
                project: Arc::clone(&proj_arc),
                transform: sparksmith_core::geometry::Transform3::IDENTITY,
                explode_axis: [0.0, 0.0, 1.0],
                explode_distance_mm: 0.0,
                effective_bends: Vec::new(),
            }],
            interconnects: Vec::new(),
            mechanicals: Vec::new(),
            display: AssemblyDisplayOptions::default(),
        };
        let bend = sparksmith_assembly::FlexBendRegion {
            id: "b1".into(),
            bend_line_id: None,
            axis_origin_nm: [
                sparksmith_core::units::Nm::from_mm_f64_rounded(15.0)?,
                sparksmith_core::units::Nm::ZERO,
            ],
            axis_dir_mdeg: sparksmith_core::units::Angle::from_degrees_f64_rounded(90.0)?,
            bend_radius_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(3.0)?,
            bend_angle_mdeg: sparksmith_core::units::SignedAngle::from_degrees_f64_rounded(90.0)?,
            min_bend_radius_nm: None,
        };
        let folded_input = AssemblySceneInput {
            fingerprint: 2,
            boards: vec![AssemblyBoardInput {
                effective_bends: vec![bend],
                ..flat_input.boards[0].clone()
            }],
            interconnects: Vec::new(),
            mechanicals: Vec::new(),
            display: AssemblyDisplayOptions::default(),
        };

        let mut kept = Kept::default();
        let (flat_scene, _, _, stats_flat) = build_assembly(&flat_input, None, &mut kept)?;
        let (folded_scene, folded_picks, _, stats_folded) =
            build_assembly(&folded_input, None, &mut kept)?;
        assert_eq!(stats_flat.boards_rebuilt, 1);
        assert_eq!(
            stats_folded.boards_rebuilt, 1,
            "changing effective_bends must miss KeptBoard cache and rebuild folded geometry"
        );
        assert!(
            folded_scene.bounds.max.z > flat_scene.bounds.max.z + 5.0,
            "90° rigid-flex fold must lift distal board & copper geometry into +Z (flat={}, folded={})",
            flat_scene.bounds.max.z,
            folded_scene.bounds.max.z
        );
        let sig_picks = folded_picks.pick_ids_for_board_net("flex", "FLEX_SIG");
        assert!(
            !sig_picks.is_empty(),
            "folded copper trace must keep its net pick ID"
        );
        assert!(
            folded_scene
                .geometry
                .iter()
                .any(|g| g.item == Some(sig_picks[0])),
            "folded scene geometry must retain the copper trace's pick ID"
        );
        Ok(())
    }
}

#[cfg(test)]
mod coplanar_tests;

#[cfg(test)]
mod edit_timing_tests;

#[cfg(test)]
mod memory_tests;
