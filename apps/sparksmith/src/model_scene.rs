//! GPU-ready form of a built native model, prepared on the model worker so
//! the UI thread only publishes it. Every body's faces are drawn twice:
//! once as plain opaque triangles (depth, occlusion, edges, its look's
//! colour), grouped by [`ViewLayer`] in one buffer so a layer view keeps or
//! drops whole runs of it, and once through Solidcraft's material-graph
//! stream ([`GpuScene::graphs`]), which shades them with the body's physical
//! look, clear coat and procedural pattern under the product look. The
//! buffers move into the viewport once and are never repacked on the UI
//! thread. Shadows are theme-free geometry with alpha weights; highlight
//! blocks are flat copies keyed by pick identity and view layer, so
//! selection only recolours and hidden layers drop their blocks.
//!
//!
//! Placements of a shared definition (every via of a size, each component
//! body) are not copied into the opaque buffer: each definition mesh is one
//! [`Instanced`] mesh drawn at every placement, with coarser levels for
//! placements small on screen, and highlighted by drawing the selected
//! placements again ([`Instanced::highlight`]). The same shared triangles
//! shade each placement through its look's material
//! ([`InstancedMesh::graph`]), so a shared body costs no vertices per
//! placement. Only large unplaced copper and laminate go into the stream as
//! world vertices, because the faces a layer above covers are left out of
//! the stream ([`covered`]); [`MAX_GRAPH_BYTES`] bounds those, and past it they
//! keep the plain colour of their instanced mesh.
//!
//! The material stream tests against the opaque depth without writing its
//! own, so where two of its surfaces pass the test the one drawn later
//! shows. The board's [`Stack`] decides both: a face that a body above it
//! covers whole is left out of the stream ([`covered`]), and a body that
//! lies on another without covering it (a legend on the mask, a marking on
//! a moulding, a termination on a chip) is drawn instanced after it, in
//! the stack's order ([`Slot::rank`]).
//!
//! The ground shadow follows Solidcraft's viewport `ground_shadow` (MIT,
//! upstream revision 4f3ac07, unchanged in the pinned fork; see
//! ATTRIBUTION.md), adapted to a Z-up board.
use crate::layer_view::{LayerView, ViewLayer};
use crate::pcb_renderer::{CopperReliefMap, PcbScene};
use solidcraft_viewport_gpu::view::{
    BlockBuilder, GpuScene, InstanceLook, InstancedMesh, LOD_PX, PaletteIndex, SceneBlock,
    SharedTris, TRI_SIZE, TriClass,
};
use sparksmith_core::geometry::Bounds;
use sparksmith_core::layout::grid::BoundsGrid;
use sparksmith_solidcraft::{
    geom::{Aabb3, Mesh, Vec3, prelude::*, srgb},
    look_graph::{self, LookKey, LoweredLook},
    material::BodyKind,
    scene::{Geometry, Place},
    stack::{Slot, Stack},
    viewport::surface::{OpaqueSurface, unit_direction},
};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

/// Upper bound on opaque vertex bytes per model: about 1 000 000 triangles,
/// so no board that loaded before is refused.
pub const MAX_PBR_BYTES: usize = 88 << 20;

/// Upper bound on the material stream per model. The unplaced bodies always
/// fit (the same triangle bound as [`MAX_PBR_BYTES`], at the largest vertex);
/// past it large copper and laminate bodies are drawn in their plain colour.
pub const MAX_GRAPH_BYTES: usize = 256 << 20;

/// The plain colour of a look (sRGB8), which its faces show where the material
/// stream does not draw them.
pub fn plain_colour(surface: OpaqueSurface) -> [u8; 4] {
    let b = surface.base_color();
    [
        srgb::encode8(b.x),
        srgb::encode8(b.y),
        srgb::encode8(b.z),
        255,
    ]
}

/// An empty scene whose palette holds every colour of `geometry` in order of
/// first use: the same for any layer view of the same bodies, so instanced
/// placements keep their index.
pub fn palette_of(geometry: &[Geometry]) -> GpuScene {
    let mut scene = GpuScene::default();
    for g in geometry {
        scene.color(plain_colour(g.surface));
    }
    scene
}

static NEXT_KEY: AtomicU64 = AtomicU64::new(1);

/// A fresh scene or block key, shared by every slot the viewport publishes.
pub fn next_key() -> u64 {
    NEXT_KEY.fetch_add(1, Ordering::Relaxed)
}

/// A shadow vertex: world position and opacity weight (0..1).
pub type ShadowVertex = ([f32; 3], f32);

/// Shadow triangles (three vertices each), independent of the theme.
#[derive(Default)]
pub struct Shadows {
    /// Soft ellipse just below the board, seen from above.
    pub ground: Vec<ShadowVertex>,
    /// Contact shadows under top-side packages, on the top soldermask.
    pub top: Vec<ShadowVertex>,
    /// Contact shadows under bottom-side packages.
    pub bottom: Vec<ShadowVertex>,
}

/// Deterministic 12 mm spatial chunk coordinate for incremental stream patching.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChunkKey(pub i32, pub i32);

impl ChunkKey {
    pub const SIZE_MM: f64 = 12.0;

    /// The spatial chunk containing `g`'s centre.
    pub fn of_geometry(g: &Geometry) -> Self {
        let cx = ((g.min[0] + g.max[0]) * 0.5 / Self::SIZE_MM).floor();
        let cy = ((g.min[1] + g.max[1]) * 0.5 / Self::SIZE_MM).floor();
        let clamp = |v: f64| {
            if !v.is_finite() {
                0
            } else {
                v.clamp(f64::from(i32::MIN / 2), f64::from(i32::MAX / 2)) as i32
            }
        };
        Self(clamp(cx), clamp(cy))
    }
}

/// Statistics from an incremental [`build_with`] pass (for diagnostics and tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BuildStats {
    pub meshes_reused: usize,
    pub meshes_indexed: usize,
    pub chunks_reused: usize,
    pub chunks_packed: usize,
    pub instances_reused: usize,
    pub instances_patched: usize,
}

#[derive(Clone)]
struct CachedIndexed {
    tris: Arc<SharedTris>,
    levels: Levels,
    levels_computed: bool,
}

type VertexPair = ([f32; 3], [f32; 3]);
type GraphBatch = (BodyKind, LookKey, Arc<LoweredLook>, Vec<VertexPair>);
type InstanceEntry = (Option<u64>, [[f32; 4]; 3], u32);
type InstanceSlot = (Option<u64>, [[u32; 4]; 3], u32);

#[derive(Clone)]
struct CachedChunk {
    content_hash: u64,
    tris_bytes: Vec<u8>,
    /// Shaded material-stream vertices grouped by lowered look key.
    graph_batches: Vec<GraphBatch>,
}

#[derive(Clone)]
struct CachedPlacedGraph {
    kind: BodyKind,
    look_key: LookKey,
    look: Arc<LoweredLook>,
    verts: Vec<VertexPair>,
}

#[derive(Clone, Default)]
struct CachedInstances {
    bytes: Vec<u8>,
    /// Per-slot record `(item_id, rows_f32_bits, palette_idx)` in buffer order.
    slots: Vec<InstanceSlot>,
    /// Index of each `item_id` (e.g. via pick id) into `slots` for O(1) lookup.
    by_item: HashMap<u64, usize>,
}

/// Persistent GPU-ready mesh, chunk, and instance cache kept on the model
/// worker across edits (`scene::Kept`).
#[derive(Default)]
pub struct PackedMeshCache {
    /// Fast-path `(Arc::as_ptr, film_tag) -> (Weak<Mesh>, content_key)` so
    /// unchanged `Arc<Mesh>`es avoid re-hashing their triangles.
    mesh_keys: HashMap<(usize, u64), (Weak<Mesh>, u64)>,
    /// Cached indexed `SharedTris` and quadric LOD levels by `content_key`.
    indexed: HashMap<u64, CachedIndexed>,
    /// Lowered material looks kept across builds.
    looks: HashMap<LookKey, Arc<LoweredLook>>,
    /// Incremental streamed-body chunks by `(ViewLayer, is_mask_cap, ChunkKey)`.
    chunks: HashMap<(ViewLayer, bool, ChunkKey), CachedChunk>,
    /// Cached uncovered material-stream vertices for `stream_shaded` instanced
    /// bodies (e.g. tiled laminate/mask slabs) by `(content_key, place_bits, cover_bits)`.
    placed_graphs: HashMap<u64, CachedPlacedGraph>,
    /// Item-indexed instance buffers by stable `InstancedMesh::key` for
    /// in-place dirty-diffing.
    instanced_buffers: HashMap<u64, CachedInstances>,
    /// Cached flat highlight blocks by `(item, ViewLayer)` and content hash.
    highlights: HashMap<(u64, ViewLayer), (u64, SceneBlock)>,
}

impl PackedMeshCache {
    /// Stable content-derived key for `mesh` (and `film_tag`), using the
    /// pointer fast-path when the same `Arc<Mesh>` is still alive.
    pub fn mesh_content_key(&mut self, mesh: &Arc<Mesh>, film_tag: u64) -> u64 {
        let ptr = Arc::as_ptr(mesh) as usize;
        if let Some((weak, key)) = self.mesh_keys.get(&(ptr, film_tag))
            && weak.as_ptr() == Arc::as_ptr(mesh)
            && weak.strong_count() > 0
        {
            return *key;
        }
        let key = hash_mesh_content(mesh, film_tag);
        self.mesh_keys
            .insert((ptr, film_tag), (Arc::downgrade(mesh), key));
        key
    }

    fn lower_look(&mut self, g: &Geometry) -> Result<Arc<LoweredLook>, String> {
        let key = look_graph::look_key(g.surface, g.detail);
        if let Some(look) = self.looks.get(&key) {
            return Ok(Arc::clone(look));
        }
        let look =
            Arc::new(look_graph::lower_look(g.surface, g.detail).map_err(|e| e.to_string())?);
        self.looks.insert(key, Arc::clone(&look));
        Ok(look)
    }

    /// Drop stale pointer entries whose `Arc<Mesh>` was freed.
    fn sweep_dead_pointers(&mut self) {
        self.mesh_keys
            .retain(|_, (weak, _)| weak.strong_count() > 0);
    }
}

/// Deterministic content hash of a [`Mesh`]'s geometry and `film_tag` (nonzero).
pub fn hash_mesh_content(mesh: &Mesh, film_tag: u64) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    film_tag.hash(&mut h);
    (mesh.positions.len() as u64).hash(&mut h);
    (mesh.normals.len() as u64).hash(&mut h);
    (mesh.triangles.len() as u64).hash(&mut h);
    for p in &mesh.positions {
        (p.x + 0.0).to_bits().hash(&mut h);
        (p.y + 0.0).to_bits().hash(&mut h);
        (p.z + 0.0).to_bits().hash(&mut h);
    }
    for n in &mesh.normals {
        (n.x + 0.0).to_bits().hash(&mut h);
        (n.y + 0.0).to_bits().hash(&mut h);
        (n.z + 0.0).to_bits().hash(&mut h);
    }
    for t in &mesh.triangles {
        t[0].hash(&mut h);
        t[1].hash(&mut h);
        t[2].hash(&mut h);
    }
    let k = h.finish();
    if k == 0 { 1 } else { k }
}

fn group_mesh_key(content_key: u64, look_key: LookKey, layer: ViewLayer, dup_index: u32) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    content_key.hash(&mut h);
    look_key.hash(&mut h);
    layer.hash(&mut h);
    dup_index.hash(&mut h);
    let k = h.finish();
    if k == 0 { 1 } else { k }
}

fn rows_bits(rows: [[f32; 4]; 3]) -> [[u32; 4]; 3] {
    rows.map(|r| r.map(|x| (x + 0.0).to_bits()))
}

fn write_instance_record(dst: &mut [u8], rows: [[f32; 4]; 3], color: u32) {
    let mut at = 0usize;
    for row in rows {
        for x in row {
            if let Some(slice) = dst.get_mut(at..at + 4) {
                slice.copy_from_slice(&x.to_le_bytes());
            }
            at += 4;
        }
    }
    if let Some(slice) = dst.get_mut(48..52) {
        slice.copy_from_slice(&color.to_le_bytes());
    }
}

/// Patch `cached` in place from `new_entries` (`(item_id, rows_f32, color)`),
/// returning `(reused_count, patched_count)`.
fn patch_instance_buffer(
    cached: &mut CachedInstances,
    new_entries: &[InstanceEntry],
) -> (usize, usize) {
    const STRIDE: usize = solidcraft_viewport_gpu::view::INSTANCE_SIZE;
    let new_len = new_entries.len();
    let old_len = cached.slots.len();
    let new_slots: Vec<InstanceSlot> = new_entries
        .iter()
        .map(|&(item, rows, color)| (item, rows_bits(rows), color))
        .collect();

    // Fast path 1: identical count — overwrite only dirty 52-byte slots in place.
    if new_len == old_len && cached.bytes.len() == old_len * STRIDE {
        let mut reused = 0usize;
        let mut patched = 0usize;
        let mut items_changed = false;
        for k in 0..new_len {
            if cached.slots[k] == new_slots[k] {
                reused += 1;
            } else {
                if cached.slots[k].0 != new_slots[k].0 {
                    items_changed = true;
                }
                let at = k * STRIDE;
                if let Some(dst) = cached.bytes.get_mut(at..at + STRIDE) {
                    write_instance_record(dst, new_entries[k].1, new_entries[k].2);
                }
                cached.slots[k] = new_slots[k];
                patched += 1;
            }
        }
        if items_changed {
            cached.by_item.clear();
            for (k, &(item, _, _)) in cached.slots.iter().enumerate() {
                if let Some(id) = item {
                    cached.by_item.insert(id, k);
                }
            }
        }
        return (reused, patched);
    }

    // Fast path 2/3: single localized insertion or deletion (e.g. toggling via tenting).
    if old_len > 0 && cached.bytes.len() == old_len * STRIDE {
        let prefix = cached
            .slots
            .iter()
            .zip(&new_slots)
            .take_while(|(a, b)| a == b)
            .count();
        let max_suffix = old_len.min(new_len).saturating_sub(prefix);
        let suffix = cached
            .slots
            .iter()
            .rev()
            .zip(new_slots.iter().rev())
            .take(max_suffix)
            .take_while(|(a, b)| a == b)
            .count();

        if prefix + suffix == new_len && old_len > new_len {
            // Pure deletion of `old_len - new_len` contiguous slots.
            let removed = old_len - new_len;
            let src_start = (prefix + removed) * STRIDE;
            let dst_start = prefix * STRIDE;
            cached
                .bytes
                .copy_within(src_start..old_len * STRIDE, dst_start);
            cached.bytes.truncate(new_len * STRIDE);
            cached.slots = new_slots;
            cached.by_item.clear();
            for (k, &(item, _, _)) in cached.slots.iter().enumerate() {
                if let Some(id) = item {
                    cached.by_item.insert(id, k);
                }
            }
            return (new_len, removed);
        }

        if prefix + suffix == old_len && new_len > old_len {
            // Pure insertion of `new_len - old_len` contiguous slots.
            let added = new_len - old_len;
            cached.bytes.resize(new_len * STRIDE, 0);
            let old_tail_start = prefix * STRIDE;
            let new_tail_start = (prefix + added) * STRIDE;
            cached
                .bytes
                .copy_within(old_tail_start..old_len * STRIDE, new_tail_start);
            for (k, entry) in new_entries.iter().enumerate().skip(prefix).take(added) {
                let at = k * STRIDE;
                if let Some(dst) = cached.bytes.get_mut(at..at + STRIDE) {
                    write_instance_record(dst, entry.1, entry.2);
                }
            }
            cached.slots = new_slots;
            cached.by_item.clear();
            for (k, &(item, _, _)) in cached.slots.iter().enumerate() {
                if let Some(id) = item {
                    cached.by_item.insert(id, k);
                }
            }
            return (old_len, added);
        }
    }

    // General path: reuse already-packed 52-byte records via `by_item` index.
    let mut next_bytes = vec![0u8; new_len * STRIDE];
    let mut next_by_item = HashMap::with_capacity(new_len);
    let mut reused = 0usize;
    let mut patched = 0usize;
    for (k, (&(item, rows, color), &slot)) in new_entries.iter().zip(&new_slots).enumerate() {
        let dst_at = k * STRIDE;
        let copied = if let Some(id) = item
            && let Some(&old_k) = cached.by_item.get(&id)
            && cached.slots.get(old_k) == Some(&slot)
            && let Some(src) = cached.bytes.get(old_k * STRIDE..(old_k + 1) * STRIDE)
            && let Some(dst) = next_bytes.get_mut(dst_at..dst_at + STRIDE)
        {
            dst.copy_from_slice(src);
            true
        } else {
            false
        };
        if copied {
            reused += 1;
        } else {
            if let Some(dst) = next_bytes.get_mut(dst_at..dst_at + STRIDE) {
                write_instance_record(dst, rows, color);
            }
            patched += 1;
        }
        if let Some(id) = item {
            next_by_item.insert(id, k);
        }
    }
    cached.bytes = next_bytes;
    cached.slots = new_slots;
    cached.by_item = next_by_item;
    (reused, patched)
}

/// Pre-composed translucent surface (semi-translucent amber Kapton polyimide,
/// translucent mechanical enclosure shells, dimmed non-isolated boards) kept
/// on [`ModelScene`] so Follow-the-Net X-ray and layer-view repacks preserve
/// translucency cleanly instead of dropping or turning shells opaque.
#[derive(Clone)]
pub struct TranslucentBody {
    pub item: Option<u64>,
    pub mesh: Arc<Mesh>,
    pub place: Option<Place>,
    pub rgba: [u8; 4],
}

pub struct ModelScene {
    pub geometry: Vec<sparksmith_solidcraft::scene::Geometry>,
    /// Number of leading entries in [`Self::geometry`] that belong to the opaque
    /// pass (indices `0..opaque_pick_count` match [`Instanced::bodies`] 1-to-1;
    /// indices `>= opaque_pick_count` are translucent pick bodies).
    pub opaque_pick_count: usize,
    /// Pre-composed translucent surfaces re-packed on Follow-the-Net / layer repacks.
    pub translucent: Vec<TranslucentBody>,
    /// Every body's opaque vertices (`tris`, grouped by view layer in
    /// [`ViewLayer`] order) and its palette. The viewport takes it.
    pub stream: GpuScene,
    /// Shaded PCB material stream and material table for the realistic studio
    /// renderer (`crate::pcb_renderer::PcbRenderer`).
    pub pcb: PcbScene,
    /// Blurred `2048²` top/bottom copper-height normal relief map reused across
    /// layer-view repacks without re-rasterization.
    pub copper_relief: Arc<CopperReliefMap>,
    /// Each view layer's run of `stream.tris` bytes, in buffer order.
    pub runs: Runs,
    pub shadows: Shadows,
    /// One flat block per pick identity and view layer, drawn over the model
    /// in the selection colour.
    pub highlight: Vec<(u64, ViewLayer, SceneBlock)>,
    /// The placed bodies, one instanced mesh per definition mesh, look and view layer.
    pub instanced: Vec<Instanced>,
    pub bounds: Aabb3,
    /// The board's layer stack ([`Stack::none`] for a package preview).
    pub stack: Stack,
    /// 2D spatial index over `geometry` XY bounding boxes for sub-millisecond picking.
    pub(crate) pick_grid: BoundsGrid,
    /// Build reuse statistics from the last [`build_with`] pass.
    #[allow(dead_code)]
    pub(crate) stats: BuildStats,
}

/// One definition mesh drawn at each of its placements: its shared
/// triangles (and coarser levels) and every placement of it in one view
/// layer and material.
pub struct Instanced {
    pub layer: ViewLayer,
    /// Representative body kind for studio PBR calibration & anisotropy.
    pub kind: BodyKind,
    /// The look's plain colour.
    pub colour: [u8; 4],
    /// A placement each, in `bodies` order.
    pub mesh: InstancedMesh,
    /// The material its placements are shaded with, unless the stream draws
    /// them ([`stream_shaded`]).
    pub look: Option<Arc<LoweredLook>>,
    /// Exact look identity matching `look`.
    pub look_key: LookKey,
    /// The index in [`ModelScene::geometry`] of each placement.
    pub bodies: Vec<usize>,
}

/// Fewest triangles a definition mesh is simplified from for coarser
/// levels, and fewest a level keeps.
const LOD_FROM: usize = 96;
const LOD_MIN: usize = 16;

impl Instanced {
    /// Register this group's PCB material for `mesh.key` in `pcb`.
    pub fn shade(&self, pcb: &mut PcbScene, mesh: &InstancedMesh) {
        if let Some(look) = &self.look {
            let idx = pcb.material_for(Some(self.kind), self.look_key, look);
            pcb.instanced_materials.insert(mesh.key, idx);
        }
    }

    /// The placements `keep` keeps, moved by `display`, as a mesh of the
    /// same triangles (their GPU buffers are kept).
    pub fn placed(
        &self,
        geometry: &[Geometry],
        display: Option<&Place>,
        look: InstanceLook,
        color: PaletteIndex,
        keep: impl Fn(&Geometry) -> bool,
    ) -> InstancedMesh {
        let mut out = InstancedMesh {
            key: self.mesh.key,
            tris: self.mesh.tris.clone(),
            instances: Vec::new(),
            look,
            levels: if look == self.mesh.look {
                self.mesh.levels.clone()
            } else {
                Vec::new()
            },
            closed: false,
            edges: None,
        };
        for g in self.bodies.iter().filter_map(|i| geometry.get(*i)) {
            if !keep(g) {
                continue;
            }
            // A large unplaced body is drawn where it is.
            let place = g.place.unwrap_or(Place::IDENTITY);
            let place = display.map_or(place, |d| d.then(&place));
            out.place(place.rows_f32(), color);
        }
        out
    }

    /// Its placements in the follow-the-net look `fade`, moved by
    /// `display`: those `fade` keeps as built (shaded through its look, with
    /// their coarser levels), the rest faded, see-through in the faded
    /// colour of `scene`'s palette. Both are drawn from the same shared
    /// triangles, so their GPU buffers are kept; a mesh without placements
    /// is left out.
    pub fn split(
        &self,
        scene: &mut GpuScene,
        pcb: &mut PcbScene,
        geometry: &[Geometry],
        display: Option<&Place>,
        fade: &Fade,
    ) -> Vec<InstancedMesh> {
        let solid = scene.color(self.colour);
        let kept = self.placed(geometry, display, self.mesh.look, solid, |g| fade.keeps(g));
        let faded = scene.color(fade.faded(self.colour));
        let faded = self.placed(geometry, display, InstanceLook::Faded, faded, |g| {
            !fade.keeps(g)
        });
        let kept = (kept.count() > 0).then(|| {
            self.shade(pcb, &kept);
            kept
        });
        kept.into_iter()
            .chain((faded.count() > 0).then_some(faded))
            .collect()
    }

    /// The highlighted placements, drawn again flat: the selected object's
    /// in the strong selection colour (palette entry 1 of the highlight
    /// scene), the rest of its net's in the lighter net colour (entry 0),
    /// so the picked via stands out among thousands on its net. A via's
    /// display-only bore shadow and tent dome are left out: drawn flat
    /// they would cover its open drill. A large unplaced body highlights
    /// from its own block instead ([`ModelScene::highlight`]).
    pub fn highlight(
        &self,
        geometry: &[Geometry],
        display: Option<&Place>,
        highlighted: &std::collections::HashSet<u64>,
        selected: &std::collections::HashSet<u64>,
    ) -> Option<InstancedMesh> {
        let mut out = InstancedMesh {
            key: self.mesh.key,
            tris: self.mesh.tris.clone(),
            instances: Vec::new(),
            look: InstanceLook::Opaque,
            levels: Vec::new(),
            closed: false,
            edges: None,
        };
        for g in self.bodies.iter().filter_map(|i| geometry.get(*i)) {
            let (Some(place), Some(item)) = (g.place, g.item) else {
                continue;
            };
            if matches!(g.kind, BodyKind::ViaBore | BodyKind::MaskCap) {
                continue;
            }
            let color = if selected.contains(&item) {
                PaletteIndex(1)
            } else if highlighted.contains(&item) {
                PaletteIndex(0)
            } else {
                continue;
            };
            let place = display.map_or(place, |d| d.then(&place));
            out.place(place.rows_f32(), color);
        }
        (out.count() > 0).then_some(out)
    }
}

/// A mesh's coarser levels, finest first, each with its error (mm).
type Levels = Vec<(Arc<SharedTris>, f32)>;

/// Fewest triangles of an unplaced body drawn as an indexed mesh (at one
/// placement) instead of in the vertex stream: a board's laminate and mask
/// with thousands of drill holes and openings. Indexed, each vertex is
/// stored once and the stream stays small whatever the board.
pub const LARGE_BODY: usize = 32_768;

/// Most bytes the instanced meshes may hold on the GPU (their vertices,
/// indices, levels and placements).
pub const MAX_INSTANCED_BYTES: usize = 768 << 20;

/// Whether a body goes into the vertex stream ([`pack`]): unplaced, not
/// large, and not lying on another body it covers only in part
/// ([`Slot::overlays`]), which is drawn instanced after it. Everything else
/// is drawn as an instanced mesh ([`Instanced`]).
pub fn streamed(g: &Geometry) -> bool {
    g.place.is_none() && g.mesh.triangles.len() < LARGE_BODY && !g.kind.slot(g.layer).overlays()
}

/// When a dense board's tiled board slabs would push the vertex stream past
/// `16 MiB` (e.g. thousands of via holes in 12 mm tiles), promote unplaced
/// board-level slab tiles (`Substrate`, `MaskTop`, `MaskBottom`, `OpenLaminate`)
/// into indexed [`Instanced`] meshes (~5× smaller than unindexed vertices) so
/// each tile gets a stable content-derived GPU buffer key and shades directly
/// via `pcb_inst` without bloating `PcbScene::vertices`.
const DENSE_SLAB_PROMOTE_BYTES: usize = 16 << 20;

fn promote_slabs_to_instanced(geometry: &[Geometry]) -> bool {
    let mut bytes = 0usize;
    let mut distinct_slabs: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for g in geometry.iter().filter(|g| streamed(g)) {
        bytes = bytes.saturating_add(g.mesh.triangles.len().saturating_mul(3 * TRI_SIZE));
        if is_board_slab(g) {
            distinct_slabs.insert(Arc::as_ptr(&g.mesh) as usize);
        }
    }
    bytes > DENSE_SLAB_PROMOTE_BYTES && distinct_slabs.len() >= 16
}

fn is_board_slab(g: &Geometry) -> bool {
    g.item.is_none()
        && matches!(
            g.kind,
            BodyKind::Substrate | BodyKind::MaskTop | BodyKind::MaskBottom | BodyKind::OpenLaminate
        )
}

fn streamed_body(g: &Geometry, slabs_instanced: bool) -> bool {
    streamed(g) && !(slabs_instanced && is_board_slab(g))
}

/// Whether the material stream shades a body drawn instanced: a body a film
/// lies on ([`Stack::buried`]), whose covered faces the stream leaves out.
/// Promoted dense board slabs strip covered faces directly in their indexed
/// `SharedTris` and shade via `pcb_inst` so 10k-via boards stay compact.
fn stream_shaded(g: &Geometry, stack: &Stack) -> bool {
    stack.buried(g.kind, g.layer)
}

fn stream_shaded_with(g: &Geometry, stack: &Stack, slabs_instanced: bool) -> bool {
    if slabs_instanced && is_board_slab(g) {
        return false;
    }
    stream_shaded(g, stack)
}

/// The placed and the large bodies of `geometry` grouped by definition
/// mesh, material and view layer, with coarser levels of each mesh placed
/// more than once.
/// [`instance`] for bodies drawn beside a model (Component 3D decals).
pub fn instance_bodies(geometry: &[Geometry]) -> Result<Vec<Instanced>, String> {
    let mut cache = PackedMeshCache::default();
    let mut stats = BuildStats::default();
    instance_with(
        geometry,
        &Stack::none().map_err(|e| e.to_string())?,
        &mut cache,
        &mut stats,
    )
}

/// Grouped as [`instance_bodies`] says, in the stack's draw order
/// ([`Slot::rank`]; model order within a rank), reusing stable content-derived
/// mesh keys, indexed GPU buffers, quadric LODs, and in-place dirty-diffed
/// instance buffers from `cache`.
fn instance_with(
    geometry: &[Geometry],
    stack: &Stack,
    cache: &mut PackedMeshCache,
    stats: &mut BuildStats,
) -> Result<Vec<Instanced>, String> {
    let slabs_instanced = promote_slabs_to_instanced(geometry);
    let mut palette = palette_of(geometry);
    // Deduplicate instanced groups by content hash + look + layer + body kind + shading mode
    // so identical via barrels, annular rings, drill bores, and mask domes always share ONE
    // GPU mesh and ONE draw call even across distinct `Arc<Mesh>` allocations.
    let mut by: HashMap<(u64, LookKey, ViewLayer, u8, bool), usize> = HashMap::new();
    let mut content_keys: Vec<Option<(u64, bool)>> = vec![None; geometry.len()];
    let mut uses_by_content: HashMap<u64, usize> = HashMap::new();
    for (idx, g) in geometry.iter().enumerate() {
        if streamed_body(g, slabs_instanced) {
            continue;
        }
        let strip_covered = (g.place.is_none() && g.kind.slot(g.layer).overlays())
            || (slabs_instanced && is_board_slab(g));
        let film_tag = if strip_covered {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            1u8.hash(&mut h);
            std::mem::discriminant(&g.kind).hash(&mut h);
            g.layer.hash(&mut h);
            stack.mask(sparksmith_core::Layer::Top).hash(&mut h);
            stack.mask(sparksmith_core::Layer::Bottom).hash(&mut h);
            stack.has(Slot::Substrate).hash(&mut h);
            h.finish()
        } else {
            0
        };
        let content_key = cache.mesh_content_key(&g.mesh, film_tag);
        content_keys[idx] = Some((content_key, strip_covered));
        if g.place.is_some() {
            *uses_by_content.entry(content_key).or_default() += 1;
        }
    }
    struct PendingGroup {
        layer: ViewLayer,
        kind: BodyKind,
        colour: [u8; 4],
        mesh_key: u64,
        tris: Arc<SharedTris>,
        levels: Levels,
        look: Option<Arc<LoweredLook>>,
        look_key: LookKey,
        bodies: Vec<usize>,
        entries: Vec<(Option<u64>, [[f32; 4]; 3], u32)>,
    }
    let mut pending: Vec<PendingGroup> = Vec::new();
    let mut seen_group_keys: HashMap<(u64, LookKey, ViewLayer), u32> = HashMap::new();
    let mut used_indexed: HashMap<u64, CachedIndexed> = HashMap::new();
    let mut counted_shared: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut bytes = 0usize;

    for (index, g) in geometry.iter().enumerate() {
        let Some((content_key, strip_covered)) = content_keys[index] else {
            continue;
        };
        let place = g.place.unwrap_or(Place::IDENTITY);
        let layer = ViewLayer::of_body(g);
        let colour = plain_colour(g.surface);
        let look_key = look_graph::look_key(g.surface, g.detail);
        let shaded_by_stream = stream_shaded_with(g, stack, slabs_instanced);
        let look = if shaded_by_stream {
            None
        } else {
            Some(cache.lower_look(g)?)
        };
        let group_key = (content_key, look_key, layer, g.kind as u8, shaded_by_stream);
        let at = if let Some(&at) = by.get(&group_key) {
            at
        } else {
            let several = uses_by_content.get(&content_key).is_some_and(|n| *n > 1);
            let cached_entry = if let Some(entry) = used_indexed.get_mut(&content_key) {
                if several && !entry.levels_computed {
                    entry.levels = levels(&g.mesh);
                    entry.levels_computed = true;
                }
                entry.clone()
            } else if let Some(mut entry) = cache.indexed.get(&content_key).cloned() {
                if several && !entry.levels_computed {
                    entry.levels = levels(&g.mesh);
                    entry.levels_computed = true;
                    stats.meshes_indexed += 1;
                } else {
                    stats.meshes_reused += 1;
                }
                used_indexed.insert(content_key, entry.clone());
                entry
            } else {
                let view = LayerView::default();
                let shared = Arc::new(indexed(&g.mesh, |n| {
                    !(strip_covered && covered(g, n, stack, &view))
                }));
                let lods = if several { levels(&g.mesh) } else { Vec::new() };
                let entry = CachedIndexed {
                    tris: shared,
                    levels: lods,
                    levels_computed: several,
                };
                stats.meshes_indexed += 1;
                used_indexed.insert(content_key, entry.clone());
                entry
            };
            let dup = seen_group_keys
                .entry((content_key, look_key, layer))
                .or_insert(0);
            let dup_index = *dup;
            *dup = dup.saturating_add(1);
            let mesh_key = group_mesh_key(content_key, look_key, layer, dup_index);
            let lods = if several {
                cached_entry.levels
            } else {
                Vec::new()
            };
            for t in std::iter::once(&cached_entry.tris).chain(lods.iter().map(|(t, _)| t)) {
                if counted_shared.insert(Arc::as_ptr(t) as usize) {
                    bytes = bytes.saturating_add(gpu_bytes(t));
                }
            }
            let idx = pending.len();
            pending.push(PendingGroup {
                layer,
                kind: g.kind,
                colour,
                mesh_key,
                tris: cached_entry.tris,
                levels: lods,
                look,
                look_key,
                bodies: Vec::new(),
                entries: Vec::new(),
            });
            by.insert(group_key, idx);
            idx
        };
        if let Some(group) = pending.get_mut(at) {
            let color_idx = palette.color(colour).0;
            group.entries.push((g.item, place.rows_f32(), color_idx));
            group.bodies.push(index);
            bytes = bytes.saturating_add(solidcraft_viewport_gpu::view::INSTANCE_SIZE);
        }
        if bytes > MAX_INSTANCED_BYTES {
            return Err("model too large for the 3D view".into());
        }
    }

    cache.indexed = used_indexed;
    let mut next_buffers: HashMap<u64, CachedInstances> = HashMap::with_capacity(pending.len());
    let mut out: Vec<Instanced> = Vec::with_capacity(pending.len());
    for group in pending {
        let mut cached_buf = cache
            .instanced_buffers
            .remove(&group.mesh_key)
            .unwrap_or_default();
        let (reused, patched) = patch_instance_buffer(&mut cached_buf, &group.entries);
        stats.instances_reused += reused;
        stats.instances_patched += patched;
        let instances = cached_buf.bytes.clone();
        next_buffers.insert(group.mesh_key, cached_buf);
        out.push(Instanced {
            layer: group.layer,
            kind: group.kind,
            colour: group.colour,
            mesh: InstancedMesh {
                key: group.mesh_key,
                tris: group.tris,
                instances,
                look: InstanceLook::Opaque,
                levels: group.levels,
                closed: false,
                edges: None,
            },
            look: group.look,
            look_key: group.look_key,
            bodies: group.bodies,
        });
    }
    cache.instanced_buffers = next_buffers;

    out.sort_by_key(|i| {
        i.bodies
            .first()
            .and_then(|b| geometry.get(*b))
            .map_or(0, |g| g.kind.slot(g.layer).rank())
    });
    Ok(out)
}

/// Bytes a mesh's triangles take on the GPU: its vertices and indices.
pub fn gpu_bytes(tris: &SharedTris) -> usize {
    tris.vertices.len() + tris.indices.len() * 4
}

/// `mesh`'s triangles with each vertex stored once per position and
/// normal, lit by those normals (also where every triangle is flat, which
/// Solidcraft's own sharing would light by its facets alone).
fn indexed(mesh: &sparksmith_solidcraft::geom::Mesh, keep: impl Fn(Vec3) -> bool) -> SharedTris {
    let mut out = SharedTris::default();
    out.indices.reserve_exact(mesh.triangles.len() * 3);
    let mut seen: HashMap<[u32; 6], u32> = HashMap::with_capacity(mesh.positions.len());
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for t in &mesh.triangles {
        if let Some(p) = mesh.tri(t) {
            let face = unit_direction((p[1] - p[0]).cross(p[2] - p[0])).unwrap_or(Vec3::Z);
            if !keep(face) {
                continue;
            }
        }
        let corners = t.map(|i| {
            let i = usize::try_from(i).ok()?;
            Some((
                mesh.positions.get(i)?.to_f32(),
                mesh.normals.get(i)?.to_f32(),
            ))
        });
        let [Some(a), Some(b), Some(c)] = corners else {
            continue;
        };
        for (p, n) in [a, b, c] {
            let bits = [p[0], p[1], p[2], n[0], n[1], n[2]].map(|x| (x + 0.0).to_bits());
            let next =
                u32::try_from(out.vertices.len() / solidcraft_viewport_gpu::view::SHARED_SIZE)
                    .unwrap_or(u32::MAX);
            let index = *seen.entry(bits).or_insert_with(|| {
                for x in p.iter().chain(&n) {
                    out.vertices.extend_from_slice(&x.to_le_bytes());
                }
                for k in 0..3 {
                    lo[k] = lo[k].min(p[k]);
                    hi[k] = hi[k].max(p[k]);
                }
                next
            });
            out.indices.push(index);
        }
    }
    out.vertices.shrink_to_fit();
    out.bounds = [lo, hi];
    out
}

/// Coarser copies of a definition mesh, finest first, each with the error
/// (mm) the renderer weighs against [`LOD_PX`]: display only, never picked
/// or measured.
///
/// A level's outline may stray by less than a pixel long before its
/// shading does (a shallow tent dome's glossy highlight follows its
/// normals, not its outline), so a level is also held back until the whole
/// body is small on screen: [`LOD_SPAN_PX`] pixels across for a quarter of
/// the triangles, fewer the coarser it is.
fn levels(mesh: &sparksmith_solidcraft::geom::Mesh) -> Vec<(Arc<SharedTris>, f32)> {
    let n = mesh.triangles.len();
    if n < LOD_FROM {
        return Vec::new();
    }
    let targets: Vec<usize> = [4, 16, 64]
        .into_iter()
        .map(|d| n / d)
        .filter(|t| *t >= LOD_MIN)
        .collect();
    let span = mesh.bounds().diagonal();
    sparksmith_solidcraft::geom::simplify::levels(&mesh.positions, &mesh.triangles, &targets)
        .iter()
        .filter(|l| !l.triangles.is_empty())
        .map(|l| {
            let kept = l.triangles.len() as f64 / n as f64;
            // 4× fewer triangles: LOD_SPAN_PX; each further 4× halves it.
            let pixels = LOD_SPAN_PX * (4.0 * kept).sqrt();
            let error = l.error.max(span * f64::from(LOD_PX) / pixels);
            (Arc::new(smooth(l)), error as f32)
        })
        .collect()
}

/// How many pixels across a placed body is drawn from a quarter of its
/// triangles at most.
const LOD_SPAN_PX: f64 = 48.0;

/// Corners whose faces turn by more than this (cosine, about 40°) are lit
/// apart, as a crease.
const CREASE_COS: f64 = 0.766;

/// A simplified level lit smooth, as the full mesh is (a level lit flat
/// shows its facets in a glossy reflection long before its outline
/// strays): each corner's normal is the area-weighted mean of the faces
/// meeting at its vertex that turn from its own by less than a crease.
fn smooth(level: &sparksmith_solidcraft::geom::simplify::Level) -> SharedTris {
    let p = &level.positions;
    let corner = |t: &[u32; 3]| -> Option<[Vec3; 3]> {
        Some([
            *p.get(usize::try_from(t[0]).ok()?)?,
            *p.get(usize::try_from(t[1]).ok()?)?,
            *p.get(usize::try_from(t[2]).ok()?)?,
        ])
    };
    let triangles: Vec<([u32; 3], Vec3)> = level
        .triangles
        .iter()
        .filter_map(|t| {
            let [a, b, c] = corner(t)?;
            Some((*t, (b - a).cross(c - a)))
        })
        .collect();
    let mut around: Vec<Vec<usize>> = vec![Vec::new(); p.len()];
    for (k, (t, _)) in triangles.iter().enumerate() {
        for i in t {
            if let Some(list) = around.get_mut(*i as usize) {
                list.push(k);
            }
        }
    }
    let mut out = SharedTris::default();
    let mut seen: HashMap<(u32, [u32; 3]), u32> = HashMap::new();
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for (t, area) in &triangles {
        let own = unit_direction(*area).unwrap_or(Vec3::Z);
        for i in t {
            let mut sum = Vec3::new(0.0, 0.0, 0.0);
            for k in around.get(*i as usize).into_iter().flatten() {
                let Some((_, other)) = triangles.get(*k) else {
                    continue;
                };
                if unit_direction(*other).is_ok_and(|n| n.dot(own) >= CREASE_COS) {
                    sum += *other;
                }
            }
            let n = unit_direction(sum).unwrap_or(own).to_f32();
            let position = p.get(*i as usize).map_or([0.0; 3], |v| v.to_f32());
            let next =
                u32::try_from(out.vertices.len() / solidcraft_viewport_gpu::view::SHARED_SIZE)
                    .unwrap_or(u32::MAX);
            let index = *seen.entry((*i, n.map(f32::to_bits))).or_insert_with(|| {
                for x in position.iter().chain(&n) {
                    out.vertices.extend_from_slice(&x.to_le_bytes());
                }
                for k in 0..3 {
                    lo[k] = lo[k].min(position[k]);
                    hi[k] = hi[k].max(position[k]);
                }
                next
            });
            out.indices.push(index);
        }
    }
    out.bounds = [lo, hi];
    out
}

/// Each view layer's run of bytes in a PBR buffer, in buffer order.
pub type Runs = Vec<(ViewLayer, Range<usize>)>;

/// The bodies of `geometry` in buffer order: grouped by `(ViewLayer, ChunkKey)`
/// so each view layer stays one contiguous run and copper/streamed bodies can be
/// incrementally patched by `(ViewLayer, ChunkKey)`. Placed and large bodies
/// are drawn instanced instead ([`streamed`]).
#[cfg(test)]
fn ordered(geometry: &[Geometry]) -> Vec<(ViewLayer, &Geometry)> {
    ordered_with_mode(geometry, promote_slabs_to_instanced(geometry))
}

fn ordered_with_mode(geometry: &[Geometry], slabs_instanced: bool) -> Vec<(ViewLayer, &Geometry)> {
    let mut out: Vec<(ViewLayer, &Geometry)> = geometry
        .iter()
        .filter(|g| streamed_body(g, slabs_instanced))
        .map(|g| (ViewLayer::of_body(g), g))
        .collect();
    // A stable sort keeps model order inside each `(ViewLayer, is_mask_cap, ChunkKey)`.
    // Ordering `MaskCap` after flat `MaskTop`/`MaskBottom` matches the `pcb_stream` -> `pcb_inst`
    // draw order when via tent domes are drawn instanced.
    out.sort_by_key(|(layer, g)| {
        (
            *layer,
            g.kind == BodyKind::MaskCap,
            ChunkKey::of_geometry(g),
        )
    });
    out
}

/// Binary hash of the cover-layer visibility state of `view` and `stack`.
fn cover_state_key(view: &LayerView, stack: &Stack) -> u64 {
    use sparksmith_core::Layer;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for side in [Layer::Top, Layer::Bottom] {
        stack.mask(side).hash(&mut h);
        view.draws(ViewLayer::Mask(side)).hash(&mut h);
        view.draws(ViewLayer::from(Slot::Finish(side))).hash(&mut h);
        view.draws(ViewLayer::Silkscreen(side)).hash(&mut h);
    }
    stack.has(Slot::Substrate).hash(&mut h);
    view.draws(ViewLayer::Substrate).hash(&mut h);
    view.draws(ViewLayer::Bodies).hash(&mut h);
    view.draws(ViewLayer::Vias).hash(&mut h);
    for idx in 0..stack.dielectrics().len() {
        view.draws(ViewLayer::Dielectric(idx)).hash(&mut h);
    }
    h.finish()
}

/// The looks of a scene, lowered once each (a board has a few dozen).
#[derive(Default)]
struct Looks(HashMap<LookKey, Arc<LoweredLook>>);

impl Looks {
    fn get(&mut self, g: &Geometry) -> Result<Arc<LoweredLook>, String> {
        let key = look_graph::look_key(g.surface, g.detail);
        if let Some(look) = self.0.get(&key) {
            return Ok(Arc::clone(look));
        }
        let look =
            Arc::new(look_graph::lower_look(g.surface, g.detail).map_err(|e| e.to_string())?);
        self.0.insert(key, Arc::clone(&look));
        Ok(look)
    }
}

/// Least |n.z| of a face that looks to a side, and most of an upright wall.
const FLAT_NZ: f64 = 0.9;
const WALL_NZ: f64 = 0.1;

/// Whether a face of `g` with unit normal `n` lies under a film of the
/// board's `stack` that `view` shows ([`Stack::cover`]), so the material
/// stream leaves it out. The stream tests against the opaque faces' depth
/// with a bias of some pixels' depth slope (Solidcraft's overlay depth),
/// wider than a 20 µm mask when zoomed out: a covered face would shade over
/// the film above it. Its opaque copy stays, for depth. A mask's own
/// underside lies on the laminate: drawn, it shaded through the mask's top
/// as a grazing coat, grey, wherever the bias spanned the 20 µm; pad copper
/// under its 5 µm finish showed through it as a rose cast.
fn covered(g: &Geometry, n: Vec3, stack: &Stack, view: &LayerView) -> bool {
    covered_in(g, n, stack, view, None)
}

/// [`covered`] in the follow-the-net look `fade`: only a land's finish,
/// which stays solid with its pad, covers; the mask and the laminate are
/// seen through, so a followed body under them keeps its material.
fn covered_in(g: &Geometry, n: Vec3, stack: &Stack, view: &LayerView, fade: Option<&Fade>) -> bool {
    use sparksmith_core::Layer;
    let toward = if n.z.abs() >= FLAT_NZ {
        Some(if n.z > 0.0 { Layer::Top } else { Layer::Bottom })
    } else if n.z.abs() <= WALL_NZ {
        None
    } else {
        return false;
    };
    stack.cover(g.kind, g.layer, toward).is_some_and(|film| {
        view.draws(ViewLayer::from(film)) && (fade.is_none() || matches!(film, Slot::Finish(_)))
    })
}

/// The opaque vertices of the streamed bodies of `geometry` that `view` shows
/// ([`streamed`]), grouped by view layer, with each layer's run of bytes, and
/// the material stream of those and of the large copper and laminate, `decals`
/// too. See [`MAX_GRAPH_BYTES`] for bodies past the bound.
#[cfg(test)]
pub fn pack(
    geometry: &[Geometry],
    decals: &[Geometry],
    view: &LayerView,
    stack: &Stack,
) -> Result<(GpuScene, PcbScene, Runs), String> {
    pack_faded(geometry, decals, view, stack, None)
}

/// Opacity of a faded body in the follow-the-net look ([`Fade`]): its plain
/// colour at this alpha, so the few films stacked over an inner track (the
/// mask, the laminate, other copper) still let it show.
pub const FADE_ALPHA: u8 = 22;

/// Most pick identities a follow-the-net focus holds; past it the look is
/// not drawn (a focus is one net's bodies, far fewer on any real board).
pub const MAX_FOCUS: usize = 1 << 20;

/// The follow-the-net look: the bodies of the focus (a net's tracks, vias,
/// pads and fills) drawn as built, every other body faded, see-through in
/// its plain colour at [`FADE_ALPHA`] and blended by Solidcraft's
/// order-independent transparency. A display look of the cached meshes:
/// the stream is packed again ([`pack_faded`]) and instanced placements are
/// split by look ([`Instanced::split`]); no body is rebuilt.
///
/// The X-ray layer view draws the same way with an empty focus
/// ([`Fade::x_ray`]): every shown body (the copper and vias) see-through
/// at [`X_RAY_ALPHA`], so the stackup's copper reads layer over layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fade {
    focus: std::collections::BTreeSet<u64>,
    alpha: u8,
}

/// Opacity of the copper in the X-ray view ([`Fade::x_ray`]): about half,
/// so a top-side pour still shows the inner layers and the bottom under
/// it, each layer over the next.
pub const X_RAY_ALPHA: u8 = 64;

impl Fade {
    /// The look for `focus`; `None` for an empty focus (nothing to follow)
    /// or one past [`MAX_FOCUS`].
    pub fn new(focus: impl IntoIterator<Item = u64>) -> Option<Self> {
        let focus: std::collections::BTreeSet<u64> =
            focus.into_iter().take(MAX_FOCUS + 1).collect();
        (!focus.is_empty() && focus.len() <= MAX_FOCUS).then_some(Self {
            focus,
            alpha: FADE_ALPHA,
        })
    }

    /// The X-ray look: no body kept, every shown one see-through at
    /// [`X_RAY_ALPHA`].
    pub fn x_ray() -> Self {
        Self {
            focus: Default::default(),
            alpha: X_RAY_ALPHA,
        }
    }

    /// Whether this look follows a net (has a focus), not X-ray's.
    pub fn follows(&self) -> bool {
        !self.focus.is_empty()
    }

    /// Whether `g` stays solid: a body of the focus. A track's conforming
    /// mask is mask, not copper, and fades with the rest.
    pub fn keeps(&self, g: &Geometry) -> bool {
        g.kind != BodyKind::MaskCap && g.item.is_some_and(|item| self.focus.contains(&item))
    }

    /// Whether a pick identity belongs to the focused net.
    pub fn keeps_item(&self, item: u64) -> bool {
        self.focus.contains(&item)
    }

    /// The faded colour of a body of plain colour `rgba`.
    pub fn faded(&self, rgba: [u8; 4]) -> [u8; 4] {
        [rgba[0], rgba[1], rgba[2], rgba[3].min(self.alpha)]
    }
}

/// Pack pre-composed translucent surfaces (translucent Kapton coverlay,
/// translucent mechanical enclosure shells, dimmed boards) into `scene.trans`,
/// respecting optional display transform and Follow-the-Net X-ray `fade`.
pub fn pack_translucent_bodies(
    scene: &mut GpuScene,
    bodies: &[TranslucentBody],
    display: Option<&Place>,
    fade: Option<&Fade>,
) {
    for tb in bodies {
        let rgba = match fade {
            Some(f) if !tb.item.is_some_and(|id| f.keeps_item(id)) => f.faded(tb.rgba),
            _ => tb.rgba,
        };
        let place = match (display, tb.place) {
            (Some(d), Some(p)) => Some(d.then(&p)),
            (Some(d), None) => Some(*d),
            (None, p) => p,
        };
        pack_translucent_mesh(scene, &tb.mesh, place, rgba);
    }
}

/// [`pack`] in the follow-the-net look `fade`: a body it does not keep goes
/// into the see-through triangles ([`GpuScene::trans`]) in its faded colour
/// instead, without its material stream, and is left out of the runs.
pub fn pack_faded(
    geometry: &[Geometry],
    decals: &[Geometry],
    view: &LayerView,
    stack: &Stack,
    fade: Option<&Fade>,
) -> Result<(GpuScene, PcbScene, Runs), String> {
    let mut stats = BuildStats::default();
    pack_faded_with(geometry, decals, view, stack, fade, None, &mut stats)
}

/// [`pack_faded`], incrementally patching unchanged `(ViewLayer, ChunkKey)`
/// copper/stream chunks and cached `stream_shaded` placed meshes via `cache`.
fn pack_faded_with(
    geometry: &[Geometry],
    decals: &[Geometry],
    view: &LayerView,
    stack: &Stack,
    fade: Option<&Fade>,
    mut cache: Option<&mut PackedMeshCache>,
    stats: &mut BuildStats,
) -> Result<(GpuScene, PcbScene, Runs), String> {
    let slabs_instanced = promote_slabs_to_instanced(geometry);
    let bodies: Vec<(ViewLayer, &Geometry)> = ordered_with_mode(geometry, slabs_instanced)
        .into_iter()
        .filter(|(layer, _)| view.draws(*layer))
        .collect();
    let too_large = || "model too large for the 3D view".to_string();
    let total = bodies
        .iter()
        .try_fold(0usize, |n, (_, g)| {
            g.mesh
                .triangles
                .len()
                .checked_mul(3 * TRI_SIZE)
                .and_then(|b| n.checked_add(b))
        })
        .ok_or_else(too_large)?;
    if total > MAX_PBR_BYTES {
        return Err(too_large());
    }
    let mut scene = palette_of(geometry);
    let mut pcb = PcbScene::default();
    scene
        .tris
        .try_reserve_exact(total)
        .map_err(|e| e.to_string())?;
    let mut runs: Runs = Vec::new();
    let cover_key = cover_state_key(view, stack);

    if fade.is_none()
        && let Some(cache) = cache.as_deref_mut()
    {
        let mut next_chunks: HashMap<(ViewLayer, bool, ChunkKey), CachedChunk> = HashMap::new();
        let mut i = 0usize;
        while i < bodies.len() {
            let layer = bodies[i].0;
            let is_cap = bodies[i].1.kind == BodyKind::MaskCap;
            let chunk_key = ChunkKey::of_geometry(bodies[i].1);
            let start_i = i;
            i += 1;
            while i < bodies.len()
                && bodies[i].0 == layer
                && (bodies[i].1.kind == BodyKind::MaskCap) == is_cap
                && ChunkKey::of_geometry(bodies[i].1) == chunk_key
            {
                i += 1;
            }
            let slice = &bodies[start_i..i];
            let mut ch = std::collections::hash_map::DefaultHasher::new();
            layer.hash(&mut ch);
            is_cap.hash(&mut ch);
            chunk_key.hash(&mut ch);
            cover_key.hash(&mut ch);
            (slice.len() as u64).hash(&mut ch);
            for (_, g) in slice {
                let mesh_key = cache.mesh_content_key(&g.mesh, 0);
                mesh_key.hash(&mut ch);
                let colour = scene.color(plain_colour(g.surface));
                colour.0.hash(&mut ch);
                look_graph::look_key(g.surface, g.detail).hash(&mut ch);
                std::mem::discriminant(&g.kind).hash(&mut ch);
                g.layer.hash(&mut ch);
                g.dielectric.hash(&mut ch);
            }
            let content_hash = ch.finish();
            let run_start = scene.tris.len();
            if let Some(cached) = cache
                .chunks
                .get(&(layer, is_cap, chunk_key))
                .filter(|c| c.content_hash == content_hash)
            {
                scene.tris.extend_from_slice(&cached.tris_bytes);
                for (kind, look_key, look, verts) in &cached.graph_batches {
                    let material = pcb.material_for(Some(*kind), *look_key, look);
                    for &(p, n) in verts {
                        pcb.vertex(material, p, n);
                    }
                }
                next_chunks.insert((layer, is_cap, chunk_key), cached.clone());
                stats.chunks_reused += 1;
            } else {
                let mut graph_batches: Vec<GraphBatch> = Vec::new();
                for (_, g) in slice {
                    let colour = scene.color(plain_colour(g.surface));
                    let look_key = look_graph::look_key(g.surface, g.detail);
                    let look = cache.lower_look(g)?;
                    let material = pcb.material_for(Some(g.kind), look_key, &look);
                    let batch = match graph_batches.last_mut() {
                        Some((last_kind, last_key, _, verts))
                            if *last_kind == g.kind && *last_key == look_key =>
                        {
                            verts
                        }
                        _ => {
                            graph_batches.push((g.kind, look_key, Arc::clone(&look), Vec::new()));
                            // Newly pushed element exists immediately.
                            let last = graph_batches.len() - 1;
                            &mut graph_batches[last].3
                        }
                    };
                    for indices in &g.mesh.triangles {
                        let Some(p) = g.mesh.tri(indices) else {
                            continue;
                        };
                        let face = (p[1] - p[0]).cross(p[2] - p[0]);
                        let face = unit_direction(face).unwrap_or(Vec3::Z);
                        let shaded = !covered_in(g, face, stack, view, None);
                        for (corner, index) in p.iter().zip(indices) {
                            let normal = usize::try_from(*index)
                                .ok()
                                .and_then(|i| g.mesh.normals.get(i))
                                .and_then(|n| unit_direction(*n).ok())
                                .unwrap_or(face);
                            let (p, n) = (corner.to_f32(), normal.to_f32());
                            scene.tri(p, n, colour);
                            if shaded {
                                pcb.vertex(material, p, n);
                                batch.push((p, n));
                            }
                        }
                    }
                }
                graph_batches.retain(|(_, _, _, v)| !v.is_empty());
                let tris_bytes = scene.tris[run_start..].to_vec();
                next_chunks.insert(
                    (layer, is_cap, chunk_key),
                    CachedChunk {
                        content_hash,
                        tris_bytes,
                        graph_batches,
                    },
                );
                stats.chunks_packed += 1;
            }
            let run_end = scene.tris.len();
            match runs.last_mut() {
                Some((last, run)) if *last == layer => run.end = run_end,
                _ => runs.push((layer, run_start..run_end)),
            }
        }
        cache.chunks = next_chunks;
    } else {
        let mut looks = Looks::default();
        for (layer, g) in bodies {
            if let Some(fade) = fade.filter(|f| !f.keeps(g)) {
                let colour = scene.color(fade.faded(plain_colour(g.surface)));
                faded_tris(&mut scene, g, colour)?;
                continue;
            }
            let start = scene.tris.len();
            let colour = scene.color(plain_colour(g.surface));
            let look_key = look_graph::look_key(g.surface, g.detail);
            let look = looks.get(g)?;
            let material = pcb.material_for(Some(g.kind), look_key, &look);
            for indices in &g.mesh.triangles {
                let Some(p) = g.mesh.tri(indices) else {
                    continue;
                };
                let face = (p[1] - p[0]).cross(p[2] - p[0]);
                let face = unit_direction(face).unwrap_or(Vec3::Z);
                let shaded = !covered_in(g, face, stack, view, fade);
                for (corner, index) in p.iter().zip(indices) {
                    let normal = usize::try_from(*index)
                        .ok()
                        .and_then(|i| g.mesh.normals.get(i))
                        .and_then(|n| unit_direction(*n).ok())
                        .unwrap_or(face);
                    let (p, n) = (corner.to_f32(), normal.to_f32());
                    scene.tri(p, n, colour);
                    if shaded {
                        pcb.vertex(material, p, n);
                    }
                }
            }
            let end = scene.tris.len();
            match runs.last_mut() {
                Some((last, run)) if *last == layer => run.end = end,
                _ => runs.push((layer, start..end)),
            }
        }
    }
    pack_placed_with(
        &mut pcb,
        geometry,
        decals,
        view,
        stack,
        fade,
        slabs_instanced,
        cover_key,
        cache,
    )?;
    Ok((scene, pcb, runs))
}

/// `g`'s triangles into `scene`'s see-through triangles in `colour`, lit by
/// its normals as its opaque copy is.
fn faded_tris(scene: &mut GpuScene, g: &Geometry, colour: PaletteIndex) -> Result<(), String> {
    let bytes = g
        .mesh
        .triangles
        .len()
        .checked_mul(3 * TRI_SIZE)
        .ok_or("model too large for the 3D view")?;
    scene.trans.try_reserve(bytes).map_err(|e| e.to_string())?;
    for indices in &g.mesh.triangles {
        let Some(p) = g.mesh.tri(indices) else {
            continue;
        };
        let face = (p[1] - p[0]).cross(p[2] - p[0]);
        let face = unit_direction(face).unwrap_or(Vec3::Z);
        for (corner, index) in p.iter().zip(indices) {
            let normal = usize::try_from(*index)
                .ok()
                .and_then(|i| g.mesh.normals.get(i))
                .and_then(|n| unit_direction(*n).ok())
                .unwrap_or(face);
            scene.trans_tri(corner.to_f32(), normal.to_f32(), colour);
        }
    }
    Ok(())
}

/// The instanced bodies the stream shades ([`stream_shaded`]) that `view`
/// shows, fewest placements of a definition first; past [`MAX_GRAPH_BYTES`]
/// the rest keep their plain colour.
#[allow(clippy::too_many_arguments)]
fn pack_placed_with(
    pcb: &mut PcbScene,
    geometry: &[Geometry],
    decals: &[Geometry],
    view: &LayerView,
    stack: &Stack,
    fade: Option<&Fade>,
    slabs_instanced: bool,
    cover_key: u64,
    cache: Option<&mut PackedMeshCache>,
) -> Result<(), String> {
    let mut uses: HashMap<usize, usize> = HashMap::new();
    // A faded body is drawn see-through, which no material shades.
    let placed: Vec<&Geometry> = geometry
        .iter()
        .chain(decals)
        .filter(|g| {
            !streamed_body(g, slabs_instanced)
                && stream_shaded_with(g, stack, slabs_instanced)
                && view.draws(ViewLayer::of_body(g))
                && fade.is_none_or(|f| f.keeps(g))
        })
        .inspect(|g| *uses.entry(Arc::as_ptr(&g.mesh) as usize).or_default() += 1)
        .collect();
    let mut order: Vec<&Geometry> = placed;
    order.sort_by_key(|g| {
        uses.get(&(Arc::as_ptr(&g.mesh) as usize))
            .copied()
            .unwrap_or(0)
    });
    if fade.is_none()
        && let Some(cache) = cache
    {
        let mut next_placed: HashMap<u64, CachedPlacedGraph> = HashMap::new();
        for g in order {
            if pcb.stream_bytes() > MAX_GRAPH_BYTES {
                break;
            }
            let place = g.place.unwrap_or(Place::IDENTITY);
            let look_key = look_graph::look_key(g.surface, g.detail);
            let mesh_key = cache.mesh_content_key(&g.mesh, 0);
            let key = {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                mesh_key.hash(&mut h);
                look_key.hash(&mut h);
                cover_key.hash(&mut h);
                std::mem::discriminant(&g.kind).hash(&mut h);
                g.layer.hash(&mut h);
                for row in place.0 {
                    for x in row {
                        (x + 0.0).to_bits().hash(&mut h);
                    }
                }
                h.finish()
            };
            if let Some(cached) = cache
                .placed_graphs
                .get(&key)
                .or_else(|| next_placed.get(&key))
                .cloned()
            {
                let material = pcb.material_for(Some(cached.kind), cached.look_key, &cached.look);
                for &(at, n) in &cached.verts {
                    pcb.vertex(material, at, n);
                }
                next_placed.insert(key, cached);
                continue;
            }
            let look = cache.lower_look(g)?;
            let material = pcb.material_for(Some(g.kind), look_key, &look);
            let mut verts = Vec::new();
            for indices in &g.mesh.triangles {
                let Some(p) = g.mesh.tri(indices) else {
                    continue;
                };
                let face = (p[1] - p[0]).cross(p[2] - p[0]);
                let face = unit_direction(face).unwrap_or(Vec3::Z);
                if covered_in(
                    g,
                    unit_direction(place.vector(face)).unwrap_or(face),
                    stack,
                    view,
                    None,
                ) {
                    continue;
                }
                for (corner, index) in p.iter().zip(indices) {
                    let normal = usize::try_from(*index)
                        .ok()
                        .and_then(|i| g.mesh.normals.get(i))
                        .and_then(|n| unit_direction(*n).ok())
                        .unwrap_or(face);
                    let at = place.point(*corner).to_f32();
                    let n = unit_direction(place.vector(normal))
                        .unwrap_or(normal)
                        .to_f32();
                    pcb.vertex(material, at, n);
                    verts.push((at, n));
                }
            }
            next_placed.insert(
                key,
                CachedPlacedGraph {
                    kind: g.kind,
                    look_key,
                    look,
                    verts,
                },
            );
        }
        cache.placed_graphs = next_placed;
        return Ok(());
    }
    let mut looks = Looks::default();
    for g in order {
        if pcb.stream_bytes() > MAX_GRAPH_BYTES {
            break;
        }
        let look_key = look_graph::look_key(g.surface, g.detail);
        let look = looks.get(g)?;
        let material = pcb.material_for(Some(g.kind), look_key, &look);
        let place = g.place.unwrap_or(Place::IDENTITY);
        for indices in &g.mesh.triangles {
            let Some(p) = g.mesh.tri(indices) else {
                continue;
            };
            let face = (p[1] - p[0]).cross(p[2] - p[0]);
            let face = unit_direction(face).unwrap_or(Vec3::Z);
            if covered_in(
                g,
                unit_direction(place.vector(face)).unwrap_or(face),
                stack,
                view,
                fade,
            ) {
                continue;
            }
            for (corner, index) in p.iter().zip(indices) {
                let normal = usize::try_from(*index)
                    .ok()
                    .and_then(|i| g.mesh.normals.get(i))
                    .and_then(|n| unit_direction(*n).ok())
                    .unwrap_or(face);
                let at = place.point(*corner).to_f32();
                let n = unit_direction(place.vector(normal))
                    .unwrap_or(normal)
                    .to_f32();
                pcb.vertex(material, at, n);
            }
        }
    }
    Ok(())
}

/// Keep only the runs of `bytes` that `view` shows, in place: a move of
/// the kept bytes toward the front, never a repack. `runs` describe
/// `bytes` as [`pack`] laid it out.
pub fn keep_visible(bytes: &mut Vec<u8>, runs: &[(ViewLayer, Range<usize>)], view: &LayerView) {
    let mut end = 0;
    for (layer, run) in runs {
        if !view.draws(*layer) || run.end > bytes.len() || run.start > run.end {
            continue;
        }
        let len = run.end - run.start;
        if run.start != end {
            bytes.copy_within(run.clone(), end);
        }
        end += len;
    }
    bytes.truncate(end);
}

/// The scene of a model's `geometry` on a board of `stack`
/// ([`Stack::none`] for a package preview).
pub fn build(geometry: Vec<Geometry>, stack: &Stack) -> Result<ModelScene, String> {
    build_with(geometry, stack, &mut PackedMeshCache::default())
}

/// [`build`], reusing stable content-derived GPU mesh keys, cached quadric
/// LODs, incremental `(ViewLayer, ChunkKey)` copper chunks, dirty-diffed
/// instance buffers, and cached highlight blocks from `cache`.
pub fn build_with(
    geometry: Vec<Geometry>,
    stack: &Stack,
    cache: &mut PackedMeshCache,
) -> Result<ModelScene, String> {
    build_with_shells(geometry, &[], stack, cache)
}

/// [`build_with`], additionally composing linked SolidCraft `.sc` mechanical
/// enclosure shells via the shared [`append_mechanical_shells`] helper.
///
/// Passes `bounds_opt = None` so toggling `Hidden ↔ XRay ↔ Solid` never
/// expands PCB bounds, never triggers unwanted camera re-fit, and never
/// produces an oversized ground shadow.
pub fn build_with_shells(
    mut geometry: Vec<Geometry>,
    mechanicals: &[AssemblyMechanicalSlice<'_>],
    stack: &Stack,
    cache: &mut PackedMeshCache,
) -> Result<ModelScene, String> {
    let mut stats = BuildStats::default();
    let (mut stream, mut pcb, runs) = pack_faded_with(
        &geometry,
        &[],
        &LayerView::default(),
        stack,
        None,
        Some(cache),
        &mut stats,
    )?;
    let copper_relief = Arc::new(CopperReliefMap::build(&geometry));
    pcb.copper_relief = Some(Arc::clone(&copper_relief));
    let mut bounds = Aabb3::EMPTY;
    let mut flat_groups: Vec<(u64, ViewLayer, Vec<usize>)> = Vec::new();
    let mut index: HashMap<(u64, ViewLayer), usize> = HashMap::new();
    for (bi, g) in geometry.iter().enumerate() {
        bounds.add(Vec3::new(g.min[0], g.min[1], g.min[2]));
        bounds.add(Vec3::new(g.max[0], g.max[1], g.max[2]));
        // A placed body highlights from its instanced mesh.
        let Some(item) = g.item.filter(|_| g.place.is_none()) else {
            continue;
        };
        let segment = ViewLayer::of_body(g);
        let at = *index.entry((item, segment)).or_insert_with(|| {
            flat_groups.push((item, segment, Vec::new()));
            flat_groups.len() - 1
        });
        if let Some((_, _, bodies)) = flat_groups.get_mut(at) {
            bodies.push(bi);
        }
    }
    let mut next_highlights: HashMap<(u64, ViewLayer), (u64, SceneBlock)> =
        HashMap::with_capacity(flat_groups.len());
    let mut highlight = Vec::with_capacity(flat_groups.len());
    for (item, segment, body_indices) in flat_groups {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (body_indices.len() as u64).hash(&mut h);
        for &bi in &body_indices {
            if let Some(g) = geometry.get(bi) {
                cache.mesh_content_key(&g.mesh, 0).hash(&mut h);
            }
        }
        let block_hash = h.finish();
        let block = if let Some((prev_hash, prev_block)) = cache.highlights.get(&(item, segment))
            && *prev_hash == block_hash
        {
            prev_block.clone()
        } else {
            let mut builder = BlockBuilder::default();
            for &bi in &body_indices {
                let Some(g) = geometry.get(bi) else {
                    continue;
                };
                builder.begin_body();
                for indices in &g.mesh.triangles {
                    if let Some(p) = g.mesh.tri(indices) {
                        builder.triangle(
                            p.map(|p| p.to_f32()),
                            [[0.0; 3]; 3],
                            PaletteIndex(0),
                            TriClass::Opaque,
                        );
                    }
                }
                builder.end_body();
            }
            SceneBlock {
                key: next_key(),
                bytes: builder.freeze(),
            }
        };
        next_highlights.insert((item, segment), (block_hash, block.clone()));
        highlight.push((item, segment, block));
    }
    cache.highlights = next_highlights;

    let shadows = shadows(&geometry, &bounds, stack);
    let mut translucent_pick_geometry: Vec<Geometry> = Vec::new();
    let mut translucent_bodies: Vec<TranslucentBody> = Vec::new();
    append_mechanical_shells(
        mechanicals,
        &mut geometry,
        &mut translucent_pick_geometry,
        &mut translucent_bodies,
        None,
    )?;
    let opaque_pick_count = geometry.len();
    let instanced = instance_with(&geometry, stack, cache, &mut stats)?;
    if !translucent_bodies.is_empty() {
        pack_translucent_bodies(&mut stream, &translucent_bodies, None, None);
        geometry.extend(translucent_pick_geometry);
    }
    let pick_grid = BoundsGrid::new(
        geometry.iter().map(|g| {
            Some(Bounds {
                min: [g.min[0], g.min[1]],
                max: [g.max[0], g.max[1]],
            })
        }),
        0.0,
    );
    cache.sweep_dead_pointers();
    Ok(ModelScene {
        instanced,
        geometry,
        opaque_pick_count,
        translucent: translucent_bodies,
        stream,
        pcb,
        copper_relief,
        runs,
        shadows,
        highlight,
        bounds,
        stack: stack.clone(),
        pick_grid,
        stats,
    })
}

/// Segments per ellipse ring and rings (radius share, weight), from the
/// middle out, fading to nothing.
const GROUND_SEGMENTS: usize = 48;
const GROUND_RINGS: [(f64, f32); 4] = [(0.0, 1.0), (0.55, 0.75), (0.85, 1.0 / 3.0), (1.0, 0.0)];
/// Contact rings: offset from the body footprint (share of the shadow's
/// reach) and weight: darkest along the body's foot, then a soft tail.
const CONTACT_RINGS: [(f64, f32); 4] = [(0.0, 1.0), (0.1, 0.75), (0.4, 0.3), (1.0, 0.0)];
/// A contact shadow reaches out this share of the body's height above the
/// board, within these bounds (mm): a tall part shades more of the board
/// round it than a chip, whatever its plan size.
const CONTACT_REACH_SHARE: f64 = 0.8;
const CONTACT_REACH_MM: [f64; 2] = [0.3, 2.0];
/// Arc steps per rounded corner of a contact ring.
const CORNER_STEPS: usize = 4;
/// Height of a contact shadow above the board's surface (mm).
const CONTACT_LIFT: f64 = sparksmith_solidcraft::stack::PROUD_MM;

/// The ground shadow, and contact shadows under the packages on the board's
/// outer surface on each side ([`Stack::surface`]: the mask, or the
/// laminate where a side has none). A package preview has no board.
fn shadows(geometry: &[Geometry], bounds: &Aabb3, stack: &Stack) -> Shadows {
    use sparksmith_core::Layer;
    let mut out = Shadows::default();
    ground(&mut out.ground, bounds);
    if !stack.has(Slot::Substrate) {
        return out;
    }
    let (top, bottom) = (stack.surface(Layer::Top), stack.surface(Layer::Bottom));
    // The shadow lies on the highest outer film: the mask over copper (a
    // pour, a track), else it would be hidden under it, or the plated
    // finish on a side without mask.
    let crown = |side: Layer| {
        let height = if stack.mask(side) {
            stack
                .mask_laminate_mm()
                .max(stack.copper(side) + stack.mask_mm())
        } else {
            stack.copper(side) + stack.finish_mm()
        };
        stack.z(side, height)
    };
    let (top_film, bottom_film) = (crown(Layer::Top), crown(Layer::Bottom));
    // The whole package's height (a module's can, not only its board).
    let mut spans: std::collections::HashMap<u64, [f64; 2]> = std::collections::HashMap::new();
    for g in geometry.iter().filter(|g| g.kind.is_envelope()) {
        if let Some(item) = g.item {
            let span = spans.entry(item).or_insert([g.min[2], g.max[2]]);
            *span = [span[0].min(g.min[2]), span[1].max(g.max[2])];
        }
    }
    let reach = |height: f64| {
        (CONTACT_REACH_SHARE * height).clamp(CONTACT_REACH_MM[0], CONTACT_REACH_MM[1])
    };
    for body in package_bodies(geometry) {
        let corners = footprint(body);
        let [low, high] = body
            .item
            .and_then(|item| spans.get(&item).copied())
            .unwrap_or([body.min[2], body.max[2]]);
        if body.min[2] >= top - 1e-6 {
            contact(
                &mut out.top,
                &corners,
                top_film + CONTACT_LIFT,
                reach(high - top),
            );
        } else if body.max[2] <= bottom + 1e-6 {
            let reach = reach(bottom - low);
            contact(&mut out.bottom, &corners, bottom_film - CONTACT_LIFT, reach);
        }
    }
    out
}

/// One body per package for its contact shadow: an envelope, or the
/// lowest body of a generated model (its moulding or ceramic, not an
/// overcoat or marking that sits on it). Bodies without a pick identity
/// stand alone.
fn package_bodies(geometry: &[Geometry]) -> Vec<&Geometry> {
    let mut out: Vec<&Geometry> = Vec::new();
    for body in geometry.iter().filter(|g| g.kind.is_envelope()) {
        let same = body
            .item
            .and_then(|item| out.iter().position(|b| b.item == Some(item)));
        match same {
            Some(k) if body.min[2] < out[k].min[2] => out[k] = body,
            Some(_) => {}
            None => out.push(body),
        }
    }
    out
}

fn ground(out: &mut Vec<ShadowVertex>, b: &Aabb3) {
    if b.is_empty() {
        return;
    }
    let size = b.size();
    let c = b.center();
    let z = b.min.z - 1e-3 * (1.0 + b.diagonal());
    let (rx, ry) = (size.x * 0.62 + size.z * 0.15, size.y * 0.62 + size.z * 0.15);
    if !(rx > 0.0 && ry > 0.0) {
        return;
    }
    let at = |r: f64, k: usize| {
        let a = k as f64 / GROUND_SEGMENTS as f64 * std::f64::consts::TAU;
        Vec3::new(c.x + rx * r * a.cos(), c.y + ry * r * a.sin(), z).to_f32()
    };
    for w in GROUND_RINGS.windows(2) {
        let [(r0, a0), (r1, a1)] = [w[0], w[1]];
        for k in 0..GROUND_SEGMENTS {
            let (p00, p01, p10, p11) = (at(r0, k), at(r0, k + 1), at(r1, k), at(r1, k + 1));
            out.extend([(p00, a0), (p10, a1), (p11, a1)]);
            if r0 > 0.0 {
                out.extend([(p00, a0), (p11, a1), (p01, a0)]);
            }
        }
    }
}

/// A body's footprint corners (counter-clockwise, in plan). Box bodies give
/// their own four corners; anything else falls back to its plan bounds.
fn footprint(body: &Geometry) -> Vec<[f64; 2]> {
    let mut corners: Vec<[f64; 2]> = Vec::new();
    let at = |p: &Vec3| body.place.map_or(*p, |place| place.point(*p));
    for p in body.mesh.positions.iter().map(at) {
        if !corners
            .iter()
            .any(|c| (c[0] - p.x).abs() < 1e-6 && (c[1] - p.y).abs() < 1e-6)
        {
            corners.push([p.x, p.y]);
            if corners.len() > 4 {
                break;
            }
        }
    }
    if corners.len() != 4 {
        corners = vec![
            [body.min[0], body.min[1]],
            [body.max[0], body.min[1]],
            [body.max[0], body.max[1]],
            [body.min[0], body.max[1]],
        ];
    }
    let n = corners.len() as f64;
    let center = corners
        .iter()
        .fold([0.0, 0.0], |a, c| [a[0] + c[0] / n, a[1] + c[1] / n]);
    corners.sort_by(|a, b| {
        let angle = |p: &[f64; 2]| (p[1] - center[1]).atan2(p[0] - center[0]);
        angle(a).total_cmp(&angle(b))
    });
    corners
}

/// A rounded-rectangle falloff around a footprint, at height `z`,
/// fading out `reach` beyond it.
fn contact(out: &mut Vec<ShadowVertex>, corners: &[[f64; 2]], z: f64, reach: f64) {
    let n = corners.len();
    if n < 3 {
        return;
    }
    let center = corners.iter().fold([0.0, 0.0], |a, c| {
        [a[0] + c[0] / n as f64, a[1] + c[1] / n as f64]
    });
    let edge = |i: usize| {
        let (a, b) = (corners[i % n], corners[(i + 1) % n]);
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let len = dx.hypot(dy).max(1e-12);
        // Outward normal of a counter-clockwise edge.
        ([dy / len, -dx / len], len)
    };
    let ring = |offset: f64| -> Vec<[f32; 3]> {
        let mut points = Vec::with_capacity(n * (CORNER_STEPS + 1));
        for (i, &corner) in corners.iter().enumerate() {
            let (from, _) = edge(i + n - 1);
            let (to, _) = edge(i);
            let a0 = from[1].atan2(from[0]);
            let mut a1 = to[1].atan2(to[0]);
            while a1 < a0 {
                a1 += std::f64::consts::TAU;
            }
            for s in 0..=CORNER_STEPS {
                let a = a0 + (a1 - a0) * s as f64 / CORNER_STEPS as f64;
                points.push(
                    Vec3::new(
                        corner[0] + offset * a.cos(),
                        corner[1] + offset * a.sin(),
                        z,
                    )
                    .to_f32(),
                );
            }
        }
        points
    };
    let rings: Vec<(Vec<[f32; 3]>, f32)> = CONTACT_RINGS
        .iter()
        .map(|(share, weight)| (ring(share * reach), *weight))
        .collect();
    let mid = Vec3::new(center[0], center[1], z).to_f32();
    if let Some((inner, weight)) = rings.first() {
        for k in 0..inner.len() {
            let next = (k + 1) % inner.len();
            out.extend([(mid, *weight), (inner[k], *weight), (inner[next], *weight)]);
        }
    }
    for w in rings.windows(2) {
        let [(a, wa), (b, wb)] = [&w[0], &w[1]];
        for k in 0..a.len().min(b.len()) {
            let next = (k + 1) % a.len();
            out.extend([(a[k], *wa), (b[k], *wb), (b[next], *wb)]);
            out.extend([(a[k], *wa), (b[next], *wb), (a[next], *wa)]);
        }
    }
}

/// Physically calibrated material look for an assembly mesh part or linked mechanical shell.
#[derive(Clone, Debug, PartialEq)]
pub struct AssemblyPartLook {
    pub surface: OpaqueSurface,
    pub detail: sparksmith_solidcraft::material::Detail,
    pub kind: BodyKind,
    /// Opacity in `0.0..=1.0` (`< 1.0` routes into the back-to-front translucent pass).
    pub opacity: f32,
    pub role: &'static str,
}

/// Map an [`sparksmith_assembly::AssemblyMaterialKind`] into calibrated Studio PBR surface parameters
/// (FFC polyamide/copper, wire-harness jacket/crimps, B2B connectors, stiffeners, gold contacts).
pub fn assembly_material_look(
    kind: &sparksmith_assembly::AssemblyMaterialKind,
) -> Result<AssemblyPartLook, String> {
    use sparksmith_assembly::AssemblyMaterialKind as M;
    use sparksmith_solidcraft::material::Detail;

    let make_surface = |rgb: [f64; 3], metallic: f64, roughness: f64, ior: f64| {
        OpaqueSurface::new(Vec3::new(rgb[0], rgb[1], rgb[2]), metallic, roughness, ior)
            .map_err(|e| e.to_string())
    };

    match kind {
        M::KaptonPolyimide => Ok(AssemblyPartLook {
            surface: make_surface([0.78, 0.45, 0.08], 0.0, 0.30, 1.55)?,
            detail: Detail::NONE,
            kind: BodyKind::MaskTop,
            opacity: 0.68,
            role: "ffc",
        }),
        M::CopperTrace => Ok(AssemblyPartLook {
            surface: make_surface([0.85, 0.50, 0.28], 0.95, 0.24, 1.5)?,
            detail: Detail::NONE,
            kind: BodyKind::CopperTrack,
            opacity: 1.0,
            role: "ffc",
        }),
        M::GoldContact => Ok(AssemblyPartLook {
            surface: make_surface([0.95, 0.78, 0.26], 0.98, 0.20, 1.5)?,
            detail: Detail::NONE,
            kind: BodyKind::PadFinish,
            opacity: 1.0,
            role: "b2b",
        }),
        M::Stiffener => Ok(AssemblyPartLook {
            surface: make_surface([0.20, 0.22, 0.25], 0.08, 0.52, 1.5)?,
            detail: Detail::NONE,
            kind: BodyKind::Substrate,
            opacity: 1.0,
            role: "stiffener",
        }),
        M::WireInsulation { color } => {
            let rgb = match color.trim().to_ascii_uppercase().as_str() {
                "RED" => [0.78, 0.12, 0.10],
                "BLK" | "BLACK" => [0.09, 0.09, 0.10],
                "YEL" | "YELLOW" => [0.88, 0.74, 0.12],
                "GRN" | "GREEN" => [0.14, 0.56, 0.22],
                "BLU" | "BLUE" => [0.12, 0.34, 0.78],
                "WHT" | "WHITE" => [0.90, 0.90, 0.88],
                "ORG" | "ORANGE" => [0.88, 0.42, 0.08],
                "VIO" | "VIOLET" | "PUR" | "PURPLE" => [0.46, 0.18, 0.68],
                "BRN" | "BROWN" => [0.40, 0.22, 0.10],
                "GRY" | "GRAY" | "GREY" => [0.46, 0.49, 0.53],
                _ => [0.45, 0.48, 0.52],
            };
            Ok(AssemblyPartLook {
                surface: make_surface(rgb, 0.0, 0.46, 1.48)?,
                detail: Detail::NONE,
                kind: BodyKind::PackageBody,
                opacity: 1.0,
                role: "harness",
            })
        }
        M::ConnectorBody => Ok(AssemblyPartLook {
            surface: make_surface([0.14, 0.14, 0.16], 0.0, 0.44, 1.52)?,
            detail: Detail::NONE,
            kind: BodyKind::PackageBody,
            opacity: 1.0,
            role: "b2b",
        }),
        M::PinMetal => Ok(AssemblyPartLook {
            surface: make_surface([0.88, 0.86, 0.78], 0.95, 0.22, 1.5)?,
            detail: Detail::NONE,
            kind: BodyKind::ModelLead,
            opacity: 1.0,
            role: "b2b",
        }),
    }
}

/// 3-state display mode for linked SolidCraft `.sc` mechanical enclosure shells,
/// shared by single-board PCB 3D and multi-PCB Assembly 3D.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MechanicalDisplayMode {
    Hidden,
    #[default]
    XRay,
    Solid,
}

impl MechanicalDisplayMode {
    /// Cycle `Hidden → X-Ray → Solid → Hidden`.
    pub fn next(self) -> Self {
        match self {
            Self::Hidden => Self::XRay,
            Self::XRay => Self::Solid,
            Self::Solid => Self::Hidden,
        }
    }

    /// Short human-readable label for UI pills and popovers.
    pub fn label(self) -> &'static str {
        match self {
            Self::Hidden => "Hidden",
            Self::XRay => "X-Ray",
            Self::Solid => "Solid",
        }
    }
}

/// Calibrated shell look for linked mechanical designs, respecting
/// `default_opacity` and [`MechanicalDisplayMode`]. Returns `Ok(None)` when
/// hidden.
pub fn mechanical_shell_look(
    default_opacity: f32,
    mode: MechanicalDisplayMode,
) -> Result<Option<AssemblyPartLook>, String> {
    let base_opacity = if default_opacity.is_finite() {
        default_opacity.clamp(0.05, 1.0)
    } else {
        0.35
    };
    let opacity = match mode {
        MechanicalDisplayMode::Hidden => return Ok(None),
        MechanicalDisplayMode::XRay => base_opacity.min(0.24),
        MechanicalDisplayMode::Solid => 1.0,
    };
    let surface = OpaqueSurface::new(Vec3::new(0.60, 0.68, 0.78), 0.08, 0.36, 1.5)
        .map_err(|e| e.to_string())?;
    Ok(Some(AssemblyPartLook {
        surface,
        detail: sparksmith_solidcraft::material::Detail::NONE,
        kind: BodyKind::ModelBody,
        opacity,
        role: "shell",
    }))
}

/// Convert a rigid [`sparksmith_core::geometry::Transform3`] plus an optional explode
/// displacement vector (in assembly millimetres) into a renderer [`Place`].
pub fn transform3_to_place(
    t: &sparksmith_core::geometry::Transform3,
    explode_offset_mm: [f64; 3],
) -> Place {
    Place([
        [
            t.rotation[0][0],
            t.rotation[0][1],
            t.rotation[0][2],
            t.translation[0] + explode_offset_mm[0],
        ],
        [
            t.rotation[1][0],
            t.rotation[1][1],
            t.rotation[1][2],
            t.translation[1] + explode_offset_mm[1],
        ],
        [
            t.rotation[2][0],
            t.rotation[2][1],
            t.rotation[2][2],
            t.translation[2] + explode_offset_mm[2],
        ],
    ])
}

/// Transform a local axis-aligned bounding box `[lo, hi]` through `place`.
pub fn transformed_aabb(lo: [f64; 3], hi: [f64; 3], place: &Place) -> ([f64; 3], [f64; 3]) {
    let mut out_min = [f64::INFINITY; 3];
    let mut out_max = [f64::NEG_INFINITY; 3];
    for mask in 0..8usize {
        let p = Vec3::new(
            if (mask & 1) == 0 { lo[0] } else { hi[0] },
            if (mask & 2) == 0 { lo[1] } else { hi[1] },
            if (mask & 4) == 0 { lo[2] } else { hi[2] },
        );
        let q = place.point(p);
        out_min[0] = out_min[0].min(q.x);
        out_min[1] = out_min[1].min(q.y);
        out_min[2] = out_min[2].min(q.z);
        out_max[0] = out_max[0].max(q.x);
        out_max[1] = out_max[1].max(q.y);
        out_max[2] = out_max[2].max(q.z);
    }
    (out_min, out_max)
}

/// Build a closed, outward-facing 6-face box [`Mesh`] spanning `[min, max]` (mm).
pub fn build_box_mesh(min: [f64; 3], max: [f64; 3]) -> Arc<Mesh> {
    let [x0, y0, z0] = [min[0].min(max[0]), min[1].min(max[1]), min[2].min(max[2])];
    let [x1, y1, z1] = [
        min[0].max(max[0]).max(x0 + 1e-3),
        min[1].max(max[1]).max(y0 + 1e-3),
        min[2].max(max[2]).max(z0 + 1e-3),
    ];
    let faces: [([Vec3; 4], Vec3); 6] = [
        (
            [
                Vec3::new(x0, y0, z1),
                Vec3::new(x1, y0, z1),
                Vec3::new(x1, y1, z1),
                Vec3::new(x0, y1, z1),
            ],
            Vec3::new(0.0, 0.0, 1.0),
        ),
        (
            [
                Vec3::new(x0, y1, z0),
                Vec3::new(x1, y1, z0),
                Vec3::new(x1, y0, z0),
                Vec3::new(x0, y0, z0),
            ],
            Vec3::new(0.0, 0.0, -1.0),
        ),
        (
            [
                Vec3::new(x1, y0, z0),
                Vec3::new(x1, y1, z0),
                Vec3::new(x1, y1, z1),
                Vec3::new(x1, y0, z1),
            ],
            Vec3::new(1.0, 0.0, 0.0),
        ),
        (
            [
                Vec3::new(x0, y1, z0),
                Vec3::new(x0, y0, z0),
                Vec3::new(x0, y0, z1),
                Vec3::new(x0, y1, z1),
            ],
            Vec3::new(-1.0, 0.0, 0.0),
        ),
        (
            [
                Vec3::new(x1, y1, z0),
                Vec3::new(x0, y1, z0),
                Vec3::new(x0, y1, z1),
                Vec3::new(x1, y1, z1),
            ],
            Vec3::new(0.0, 1.0, 0.0),
        ),
        (
            [
                Vec3::new(x0, y0, z0),
                Vec3::new(x1, y0, z0),
                Vec3::new(x1, y0, z1),
                Vec3::new(x0, y0, z1),
            ],
            Vec3::new(0.0, -1.0, 0.0),
        ),
    ];
    let mut positions = Vec::with_capacity(24);
    let mut normals = Vec::with_capacity(24);
    let mut triangles = Vec::with_capacity(12);
    let mut tri_face = Vec::with_capacity(12);
    for (face_idx, (quad, n)) in faces.into_iter().enumerate() {
        let base = positions.len() as u32;
        for p in quad {
            positions.push(p);
            normals.push(n);
        }
        triangles.push([base, base + 1, base + 2]);
        triangles.push([base, base + 2, base + 3]);
        tri_face.push(face_idx as u32);
        tri_face.push(face_idx as u32);
    }
    Arc::new(Mesh {
        positions,
        normals,
        triangles,
        tri_face,
        ..Mesh::default()
    })
}

/// Convert a pure [`sparksmith_assembly::AssemblyMeshPart`] into renderable [`Geometry`].
pub fn assembly_part_to_geometry(
    part: &sparksmith_assembly::AssemblyMeshPart,
    pick_id: Option<u64>,
    place: Option<Place>,
) -> Result<Option<Geometry>, String> {
    if part.is_empty() {
        return Ok(None);
    }
    let look = assembly_material_look(&part.material)?;
    let positions: Vec<Vec3> = part
        .positions_mm
        .iter()
        .map(|p| Vec3::new(p[0], p[1], p[2]))
        .collect();
    let normals: Vec<Vec3> = if part.normals.len() == part.positions_mm.len() {
        part.normals
            .iter()
            .map(|n| Vec3::new(n[0], n[1], n[2]))
            .collect()
    } else {
        vec![Vec3::Z; positions.len()]
    };
    let mesh = Arc::new(Mesh {
        positions,
        normals,
        triangles: part.triangles.clone(),
        ..Mesh::default()
    });
    let b = mesh.bounds();
    if b.is_empty() {
        return Ok(None);
    }
    let lo = [b.min.x, b.min.y, b.min.z];
    let hi = [b.max.x, b.max.y, b.max.z];
    let (min, max) = match place {
        Some(pl) => transformed_aabb(lo, hi, &pl),
        None => (lo, hi),
    };
    Ok(Some(Geometry {
        item: pick_id,
        kind: look.kind,
        layer: None,
        dielectric: None,
        surface: look.surface,
        detail: look.detail,
        mesh,
        place,
        volume: sparksmith_solidcraft::scene::Volume::known(part.signed_volume_mm3().abs()),
        min,
        max,
    }))
}

/// Append a mesh's triangles into `scene.trans` for back-to-front translucent rendering.
pub fn pack_translucent_mesh(
    scene: &mut GpuScene,
    mesh: &Mesh,
    place: Option<Place>,
    rgba: [u8; 4],
) {
    let color = scene.color(rgba);
    let n_verts = mesh.positions.len();
    let has_normals = mesh.normals.len() == n_verts;
    for &[a, b, c] in &mesh.triangles {
        let (ia, ib, ic) = (a as usize, b as usize, c as usize);
        if ia >= n_verts || ib >= n_verts || ic >= n_verts {
            continue;
        }
        let tri_pts = [mesh.positions[ia], mesh.positions[ib], mesh.positions[ic]];
        let tri_norms = if has_normals {
            [mesh.normals[ia], mesh.normals[ib], mesh.normals[ic]]
        } else {
            let fnm = unit_direction((tri_pts[1] - tri_pts[0]).cross(tri_pts[2] - tri_pts[0]))
                .unwrap_or(Vec3::Z);
            [fnm; 3]
        };
        for (p, n) in tri_pts.into_iter().zip(tri_norms) {
            let (wp, wn) = match place {
                Some(pl) => (pl.point(p), pl.vector(n)),
                None => (p, n),
            };
            scene.trans_tri(wp.to_f32(), wn.to_f32(), color);
        }
    }
}

/// One placed child PCB supplied to [`compose_assembly_scene`].
pub struct AssemblyBoardSlice<'a> {
    pub geometry: &'a [Geometry],
    pub place: Place,
    /// Fallback pick ID assigned to board substrate/mask bodies where `g.item.is_none()`.
    pub board_pick_id: u64,
    /// Disjoint offset added to every board body's local `g.item` pick ID so tracks,
    /// pads, vias, fills, components, and closed Net Ties stay individually pickable
    /// and cross-board net-highlightable across multiple boards.
    pub pick_offset: u64,
    /// When another board is isolated, dimmed boards render into the translucent pass.
    pub dimmed: bool,
}

/// One interconnect mesh part supplied to [`compose_assembly_scene`].
pub struct AssemblyInterconnectSlice<'a> {
    pub part: &'a sparksmith_assembly::AssemblyMeshPart,
    pub pick_id: u64,
    pub place: Option<Place>,
}

/// One linked mechanical shell supplied to [`append_mechanical_shells`] (shared
/// by single-board PCB 3D [`build_with_shells`] and multi-board [`compose_assembly_scene`]).
pub struct AssemblyMechanicalSlice<'a> {
    pub mesh: &'a Arc<Mesh>,
    pub place: Place,
    pub pick_id: u64,
    pub default_opacity: f32,
    pub mode: MechanicalDisplayMode,
}

/// Shared mechanical shell composer used identically by single-board PCB 3D
/// (`bounds_opt = None` so toggling enclosure never re-fits the camera or expands
/// board shadows) and multi-PCB Assembly 3D (`bounds_opt = Some(&mut all_bounds)`).
pub fn append_mechanical_shells(
    shells: &[AssemblyMechanicalSlice<'_>],
    opaque_geometry: &mut Vec<Geometry>,
    translucent_pick_geometry: &mut Vec<Geometry>,
    translucent_bodies: &mut Vec<TranslucentBody>,
    mut bounds_opt: Option<&mut Aabb3>,
) -> Result<(), String> {
    for mech in shells {
        let Some(look) = mechanical_shell_look(mech.default_opacity, mech.mode)? else {
            continue;
        };
        let local_bounds = mech.mesh.bounds();
        if local_bounds.is_empty() {
            continue;
        }
        let (min, max) = transformed_aabb(
            [local_bounds.min.x, local_bounds.min.y, local_bounds.min.z],
            [local_bounds.max.x, local_bounds.max.y, local_bounds.max.z],
            &mech.place,
        );
        if let Some(bounds) = bounds_opt.as_deref_mut() {
            bounds.add(Vec3::new(min[0], min[1], min[2]));
            bounds.add(Vec3::new(max[0], max[1], max[2]));
        }

        let geom = Geometry {
            item: Some(mech.pick_id),
            kind: look.kind,
            layer: None,
            dielectric: None,
            surface: look.surface,
            detail: look.detail,
            mesh: Arc::clone(mech.mesh),
            place: Some(mech.place),
            volume: sparksmith_solidcraft::scene::Volume::known(0.0),
            min,
            max,
        };
        if look.opacity < 0.999 {
            let mut rgba = plain_colour(look.surface);
            rgba[3] = (look.opacity.clamp(0.05, 0.98) * 255.0).round() as u8;
            translucent_bodies.push(TranslucentBody {
                item: Some(mech.pick_id),
                mesh: Arc::clone(mech.mesh),
                place: Some(mech.place),
                rgba,
            });
            translucent_pick_geometry.push(geom);
        } else {
            opaque_geometry.push(geom);
        }
    }
    Ok(())
}

/// Compose a live multi-board 3D assembly [`ModelScene`] from pre-built per-board geometry,
/// interconnect [`sparksmith_assembly::AssemblyMeshPart`]s, and linked mechanical shells.
///
/// Reuses every board's `Arc<Mesh>` and `cache` so transform-only updates (gizmo drag,
/// explode slider, isolate toggle, X-Ray toggle) repack only instance matrices without
/// rebuilding any native board model or re-indexing unchanged meshes.
pub fn compose_assembly_scene(
    boards: &[AssemblyBoardSlice<'_>],
    interconnects: &[AssemblyInterconnectSlice<'_>],
    mechanicals: &[AssemblyMechanicalSlice<'_>],
    cache: &mut PackedMeshCache,
) -> Result<ModelScene, String> {
    let mut opaque_geometry: Vec<Geometry> = Vec::new();
    let mut translucent_pick_geometry: Vec<Geometry> = Vec::new();
    let mut translucent_bodies: Vec<TranslucentBody> = Vec::new();
    let mut all_bounds = Aabb3::EMPTY;

    // 1. Child PCBs — keep exact `Arc<Mesh>` with composed `Place` so `PackedMeshCache`
    // gets 100% cache hits across gizmo drags & explode scrubbing, while preserving each
    // body's disjoint pick ID (`board.pick_offset + local_pick_id`, or `board.board_pick_id`
    // for untagged substrate/mask).
    for board in boards {
        for g in board.geometry {
            let local_place = g.place.unwrap_or(Place::IDENTITY);
            let combined_place = board.place.then(&local_place);
            let local_bounds = g.mesh.bounds();
            let (min, max) = if local_bounds.is_empty() {
                transformed_aabb(g.min, g.max, &board.place)
            } else {
                transformed_aabb(
                    [local_bounds.min.x, local_bounds.min.y, local_bounds.min.z],
                    [local_bounds.max.x, local_bounds.max.y, local_bounds.max.z],
                    &combined_place,
                )
            };
            all_bounds.add(Vec3::new(min[0], min[1], min[2]));
            all_bounds.add(Vec3::new(max[0], max[1], max[2]));

            let mut placed = g.clone();
            let resolved_pick_id = match g.item {
                Some(local_id) => board.pick_offset.saturating_add(local_id),
                None => board.board_pick_id,
            };
            placed.item = Some(resolved_pick_id);
            placed.place = Some(combined_place);
            placed.min = min;
            placed.max = max;

            if board.dimmed {
                let mut rgba = plain_colour(placed.surface);
                rgba[3] = 48;
                translucent_bodies.push(TranslucentBody {
                    item: placed.item,
                    mesh: Arc::clone(&placed.mesh),
                    place: placed.place,
                    rgba,
                });
                translucent_pick_geometry.push(placed);
            } else {
                opaque_geometry.push(placed);
            }
        }
    }

    // 2. Interconnects (semi-translucent amber Kapton polyimide + opaque per-pin copper/gold
    // traces, discrete harness wires, DirectMate pin contact proxies, stiffeners)
    for ic in interconnects {
        let look = assembly_material_look(&ic.part.material)?;
        let Some(mut geom) = assembly_part_to_geometry(ic.part, Some(ic.pick_id), ic.place)? else {
            continue;
        };
        if geom.place.is_none() {
            geom.place = Some(Place::IDENTITY);
        }
        all_bounds.add(Vec3::new(geom.min[0], geom.min[1], geom.min[2]));
        all_bounds.add(Vec3::new(geom.max[0], geom.max[1], geom.max[2]));
        if look.opacity < 0.999 {
            let mut rgba = plain_colour(look.surface);
            rgba[3] = (look.opacity.clamp(0.05, 0.98) * 255.0).round() as u8;
            translucent_bodies.push(TranslucentBody {
                item: geom.item,
                mesh: Arc::clone(&geom.mesh),
                place: geom.place,
                rgba,
            });
            translucent_pick_geometry.push(geom);
        } else {
            opaque_geometry.push(geom);
        }
    }

    // 3. Linked mechanical shells (shared composer: Hidden | XRay | Solid)
    append_mechanical_shells(
        mechanicals,
        &mut opaque_geometry,
        &mut translucent_pick_geometry,
        &mut translucent_bodies,
        Some(&mut all_bounds),
    )?;

    let stack = Stack::none().map_err(|e| e.to_string())?;
    let mut stats = BuildStats::default();
    let instanced = instance_with(&opaque_geometry, &stack, cache, &mut stats)?;
    let mut stream = palette_of(&opaque_geometry);
    let mut pcb = PcbScene::default();
    for group in &instanced {
        group.shade(&mut pcb, &group.mesh);
    }
    pack_translucent_bodies(&mut stream, &translucent_bodies, None, None);

    // Keep opaque bodies at `0..opaque_pick_count` so every `Instanced::bodies` index
    // maps 1-to-1 into `ModelScene::geometry`, with translucent pick bodies appended after.
    let opaque_pick_count = opaque_geometry.len();
    let mut all_pick_geometry = opaque_geometry;
    all_pick_geometry.extend(translucent_pick_geometry);

    let mut shadows = Shadows::default();
    ground(&mut shadows.ground, &all_bounds);

    let pick_grid = BoundsGrid::new(
        all_pick_geometry.iter().map(|g| {
            Some(Bounds {
                min: [g.min[0], g.min[1]],
                max: [g.max[0], g.max[1]],
            })
        }),
        0.0,
    );
    cache.sweep_dead_pointers();

    Ok(ModelScene {
        instanced,
        geometry: all_pick_geometry,
        opaque_pick_count,
        translucent: translucent_bodies,
        stream,
        pcb,
        copper_relief: Arc::new(CopperReliefMap::disabled()),
        runs: Vec::new(),
        shadows,
        highlight: Vec::new(),
        bounds: all_bounds,
        stack,
        pick_grid,
        stats,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sparksmith_core::Engine;

    /// The demo board with one routed track, so every body kind is present.
    pub(crate) fn demo_project() -> Result<sparksmith_core::Project, Box<dyn std::error::Error>> {
        let mut project = Engine::demo()?.project().clone();
        let net = project
            .nets
            .first()
            .map(|n| n.id)
            .ok_or("demo has no net")?;
        let id = project.allocate()?;
        project.tracks.push(sparksmith_core::Track {
            id,
            net,
            start: sparksmith_core::units::PointNm::from_mm_f64_rounded([5.0, 5.0])?,
            end: sparksmith_core::units::PointNm::from_mm_f64_rounded([25.0, 5.0])?,
            width_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.3)?,
            layer: sparksmith_core::CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        Ok(project)
    }

    /// The demo board with `count` through vias on a 1.27 mm grid in a strip
    /// added below it, every other one tented.
    pub(crate) fn via_project(
        count: usize,
    ) -> Result<sparksmith_core::Project, Box<dyn std::error::Error>> {
        let mut project = demo_project()?;
        let net = project
            .nets
            .first()
            .map(|n| n.id)
            .ok_or("demo has no net")?;
        let columns = 32usize;
        let rows = count.div_ceil(columns);
        let [width, depth] = project.board_size.to_mm_f64();
        project.board_size = sparksmith_core::units::PointNm::from_mm_f64_rounded([
            width.max(columns as f64 * 1.27 + 6.0),
            depth + rows as f64 * 1.27 + 4.0,
        ])?;
        for k in 0..count {
            let id = project.allocate()?;
            project.vias.push(sparksmith_core::Via {
                id,
                net,
                position: sparksmith_core::units::PointNm::from_mm_f64_rounded([
                    3.0 + (k % columns) as f64 * 1.27,
                    depth + 2.0 + (k / columns) as f64 * 1.27,
                ])?,
                drill_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.3)?,
                diameter_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.6)?,
                span: sparksmith_core::ViaSpan::Through,
                tenting: if k % 2 == 0 {
                    sparksmith_core::ViaTenting::Both
                } else {
                    sparksmith_core::ViaTenting::None
                },
                fill: Default::default(),
                backdrill: None,
                locked: false,
            });
        }
        Ok(project)
    }

    /// Bytes the GPU holds for an instanced mesh: its triangles, their
    /// levels and its placements.
    fn resident(mesh: &InstancedMesh) -> usize {
        std::iter::once(&mesh.tris)
            .chain(mesh.levels.iter().map(|(t, _)| t))
            .map(|t| gpu_bytes(t))
            .sum::<usize>()
            + mesh.instances.len()
    }

    fn is_via(kind: BodyKind) -> bool {
        matches!(kind, BodyKind::ViaCopper | BodyKind::ViaBore)
    }

    /// Every via body is a placement of a shared definition mesh: none is
    /// copied into the PBR stream or the highlight blocks, each definition
    /// is one instanced mesh in the copper material path drawn at every
    /// placement, and highlighting a via draws exactly its placements.
    #[test]
    fn vias_draw_as_placements_of_one_mesh_per_definition() -> Result<(), Box<dyn std::error::Error>>
    {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let count = 40;
        let project = via_project(count)?;
        let model = sparksmith_solidcraft::project::build(&project)?;
        let scene = build(model.geometry, &model.stack)?;
        let vias: Vec<&Geometry> = scene.geometry.iter().filter(|g| is_via(g.kind)).collect();
        assert!(vias.len() >= count, "{} via bodies", vias.len());
        assert!(
            vias.iter().all(|g| g.place.is_some()),
            "every via body is placed"
        );
        let meshes: std::collections::HashSet<usize> =
            vias.iter().map(|g| Arc::as_ptr(&g.mesh) as usize).collect();
        assert!(
            meshes.len() * 8 <= vias.len(),
            "{} meshes for {} via bodies",
            meshes.len(),
            vias.len()
        );
        // Every placed body is drawn exactly once, by its definition's mesh.
        let placed = scene.geometry.iter().filter(|g| !streamed(g)).count();
        let drawn: usize = scene.instanced.iter().map(|i| i.mesh.count()).sum();
        assert_eq!(drawn, placed);
        let mut seen_keys = std::collections::HashSet::new();
        for group in &scene.instanced {
            assert_eq!(group.mesh.count(), group.bodies.len());
            assert_eq!(group.mesh.look, InstanceLook::Opaque);
            assert!(
                seen_keys.insert(group.mesh.key),
                "each instanced group should have a unique mesh key"
            );
            let group_hash = group
                .bodies
                .first()
                .map(|at| hash_mesh_content(&scene.geometry[*at].mesh, 0));
            for (k, at) in group.bodies.iter().enumerate() {
                let g = &scene.geometry[*at];
                assert_eq!(Some(hash_mesh_content(&g.mesh, 0)), group_hash);
                assert_eq!(ViewLayer::of_body(g), group.layer);
                let rows = g.place.unwrap_or(Place::IDENTITY).rows_f32();
                let bytes: Vec<u8> = rows
                    .iter()
                    .flatten()
                    .flat_map(|x| x.to_le_bytes())
                    .collect();
                let at = k * solidcraft_viewport_gpu::view::INSTANCE_SIZE;
                assert_eq!(group.mesh.instances.get(at..at + 48), Some(&bytes[..]));
            }
        }
        // The vias' copper draws with the copper look the stream would carry.
        let copper = vias
            .iter()
            .find(|g| g.kind == BodyKind::ViaCopper)
            .ok_or("no via copper")?;
        assert!(
            scene
                .instanced
                .iter()
                .any(|i| i.colour == plain_colour(copper.surface) && i.layer == ViewLayer::Vias)
        );
        let unplaced: usize = scene
            .geometry
            .iter()
            .filter(|g| streamed(g))
            .map(|g| g.mesh.triangles.len())
            .sum();
        assert_eq!(scene.stream.tris.len(), unplaced * 3 * TRI_SIZE);
        let via = vias[7].item.ok_or("via has no pick id")?;
        assert!(scene.highlight.iter().all(|(item, _, _)| *item != via));
        let highlighted = std::collections::HashSet::from([via]);
        let shown: usize = scene
            .instanced
            .iter()
            .filter_map(|i| i.highlight(&scene.geometry, None, &highlighted, &highlighted))
            .map(|m| m.count())
            .sum();
        let placed = |g: &&Geometry| g.item == Some(via) && g.place.is_some();
        let bodies = scene.geometry.iter().filter(placed).count();
        assert!(bodies >= 2, "a via has its barrel and bore at least");
        // Its display-only bore shadow and tent dome are not drawn over.
        let copper = scene
            .geometry
            .iter()
            .filter(placed)
            .filter(|g| !matches!(g.kind, BodyKind::ViaBore | BodyKind::MaskCap))
            .count();
        assert!(copper >= 1 && copper < bodies);
        assert_eq!(shown, copper);
        Ok(())
    }

    /// A 10,000-via board in the 3D view: its vias are placements of the few
    /// definition meshes of the real via bodies, so the GPU holds a few
    /// hundred kilobytes of via triangles and one 52-byte placement per via
    /// body, where copying each into the PBR stream would exceed the view's
    /// cap many times over.
    #[test]
    fn ten_thousand_vias_hold_one_mesh_per_definition() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let model = sparksmith_solidcraft::project::build(&via_project(2)?)?;
        let mut geometry = model.geometry;
        // The first via's bodies (one tented, one open via are built): copied
        // to 10,000 places, as a real board's placements are.
        let via = geometry
            .iter()
            .find(|g| is_via(g.kind))
            .and_then(|g| g.item)
            .ok_or("no via")?;
        let bodies: Vec<Geometry> = geometry
            .iter()
            .filter(|g| g.item == Some(via) && g.place.is_some())
            .cloned()
            .collect();
        geometry.retain(|g| g.item != Some(via) || g.place.is_none());
        geometry.retain(|g| !is_via(g.kind));
        let base: usize = geometry
            .iter()
            .filter(|g| streamed(g))
            .map(|g| g.mesh.triangles.len())
            .sum();
        let others = geometry.iter().filter(|g| !streamed(g)).count();
        let vias = 10_000usize;
        for k in 0..vias {
            let shift = Place([
                [1.0, 0.0, 0.0, (k % 100) as f64 * 1.27],
                [0.0, 1.0, 0.0, (k / 100) as f64 * 1.27],
                [0.0, 0.0, 1.0, 0.0],
            ]);
            for b in &bodies {
                let place = b.place.ok_or("unplaced")?;
                let moved = |p: [f64; 3]| [p[0] + shift.0[0][3], p[1] + shift.0[1][3], p[2]];
                geometry.push(Geometry {
                    item: Some(1_000_000 + k as u64),
                    place: Some(shift.then(&place)),
                    min: moved(b.min),
                    max: moved(b.max),
                    ..b.clone()
                });
            }
        }
        let started = std::time::Instant::now();
        let scene = build(geometry, &crate::test_stack()?)?;
        let built = started.elapsed();
        let placed = vias * bodies.len();
        assert_eq!(
            scene
                .instanced
                .iter()
                .map(|i| i.mesh.count())
                .sum::<usize>(),
            placed + others
        );
        // One mesh per definition body, shared by every placement.
        let tris: std::collections::HashSet<usize> = scene
            .instanced
            .iter()
            .filter(|i| i.bodies.iter().any(|b| is_via(scene.geometry[*b].kind)))
            .map(|i| Arc::as_ptr(&i.mesh.tris) as usize)
            .collect();
        assert_eq!(tris.len(), bodies.iter().filter(|b| is_via(b.kind)).count());
        assert_eq!(
            scene.stream.tris.len(),
            base * 3 * TRI_SIZE,
            "no via in the stream"
        );
        let triangles: usize = bodies.iter().map(|b| b.mesh.triangles.len()).sum();
        let copied = vias * triangles * 3 * TRI_SIZE;
        let held: usize = scene.instanced.iter().map(|i| resident(&i.mesh)).sum();
        let placements: usize = scene.instanced.iter().map(|i| i.mesh.instances.len()).sum();
        assert_eq!(
            placements,
            (placed + others) * solidcraft_viewport_gpu::view::INSTANCE_SIZE
        );
        let meshes = held - placements;
        eprintln!(
            "10,000 vias: {} bodies, {triangles} triangles a via; instanced {meshes} B of meshes + {placements} B of placements; copied {copied} B; scene built in {built:?}",
            placed
        );
        assert!(copied > 10 * MAX_PBR_BYTES, "copied: {copied}");
        assert!(meshes < 1 << 20, "via meshes: {meshes} B");
        assert!(held < 8 << 20, "on the GPU: {held} B");
        Ok(())
    }

    fn demo_scene() -> Result<ModelScene, Box<dyn std::error::Error>> {
        let model = sparksmith_solidcraft::project::build(&demo_project()?)?;
        Ok(build(model.geometry, &model.stack)?)
    }

    #[test]
    fn pbr_bytes_hold_three_vertices_per_triangle_in_one_run_per_layer()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let scene = demo_scene()?;
        let bytes = |layer: ViewLayer| {
            3 * TRI_SIZE
                * scene
                    .geometry
                    .iter()
                    .filter(|g| streamed(g) && ViewLayer::of_body(g) == layer)
                    .map(|g| g.mesh.triangles.len())
                    .sum::<usize>()
        };
        // The runs tile the buffer in layer order, one per layer.
        let mut at = 0;
        for window in scene.runs.windows(2) {
            assert!(window[0].0 < window[1].0, "{:?}", scene.runs);
        }
        for (layer, run) in &scene.runs {
            assert_eq!(run.start, at);
            assert_eq!(run.len(), bytes(*layer), "{layer:?}");
            at = run.end;
        }
        assert_eq!(at, scene.stream.tris.len());
        // Component bodies and the films and markings on them are drawn
        // instanced, after the stream ([`streamed`]).
        for layer in [
            ViewLayer::Substrate,
            ViewLayer::Mask(sparksmith_core::Layer::Top),
            ViewLayer::Copper(sparksmith_core::CopperLayer::Top),
        ] {
            assert!(scene.runs.iter().any(|(l, _)| *l == layer), "{layer:?}");
        }
        Ok(())
    }

    /// Hiding layers in place gives exactly the bytes a fresh pack of the
    /// shown bodies gives: the same vertices, nothing rebuilt.
    #[test]
    fn keeping_visible_runs_matches_packing_only_the_shown_bodies()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        use sparksmith_core::{CopperLayer, Layer};
        let scene = demo_scene()?;
        let views = [
            LayerView::substrate_hidden(true, &scene.stack),
            {
                let mut v = LayerView::default();
                v.set(ViewLayer::Mask(Layer::Top), false);
                v
            },
            {
                let mut v = LayerView::default();
                v.set(ViewLayer::Bodies, false);
                v.set(ViewLayer::Copper(CopperLayer::Top), false);
                v
            },
            LayerView::default(),
        ];
        for view in views {
            let mut kept = scene.stream.tris.clone();
            keep_visible(&mut kept, &scene.runs, &view);
            let (packed, pcb_packed, runs) = pack(&scene.geometry, &[], &view, &scene.stack)?;
            assert_eq!(kept, packed.tris, "{view:?}");
            assert!(runs.iter().all(|(l, _)| view.draws(*l)));
            if view != LayerView::default() {
                assert!(
                    kept.len() < scene.stream.tris.len(),
                    "{view:?} hides something"
                );
                // Not always smaller: hiding a mask shows the laminate and
                // the tracks it covered (and drops its own underside).
                assert_ne!(
                    pcb_packed.vertices, scene.pcb.vertices,
                    "{view:?} changes its material stream too"
                );
            }
        }
        Ok(())
    }

    /// A board without mask keeps its laminate's look and its copper's
    /// finish: the stack, not the mask's view toggle (shown), says nothing
    /// lies on the laminate; outer copper lies under the finish that plates
    /// it all, and laminate in a mask opening under nothing. Its packages
    /// still cast contact shadows, at the height of the plated copper's
    /// finish, so a pour round a part does not hide its shadow.
    #[test]
    fn a_side_without_mask_keeps_its_laminate_and_copper() -> Result<(), Box<dyn std::error::Error>>
    {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        use sparksmith_core::Layer;
        let mut project = demo_project()?;
        project.stackup.mask_top = false;
        project.stackup.mask_bottom = false;
        let model = sparksmith_solidcraft::project::build(&project)?;
        let scene = build(model.geometry, &model.stack)?;
        let view = LayerView::default();
        assert!(view.draws(ViewLayer::Mask(Layer::Top)), "the toggle is on");
        let mut tracks = 0;
        for g in &scene.geometry {
            match g.kind {
                BodyKind::Substrate => {
                    for n in [Vec3::Z, -Vec3::Z] {
                        assert!(!covered(g, n, &scene.stack, &view), "laminate {n:?}");
                    }
                }
                BodyKind::CopperTrack => {
                    let Some(side) = g.layer.and_then(sparksmith_core::CopperLayer::side) else {
                        continue;
                    };
                    let out = if side == Layer::Top {
                        Vec3::Z
                    } else {
                        -Vec3::Z
                    };
                    assert_eq!(
                        scene.stack.cover(g.kind, g.layer, Some(side)),
                        Some(Slot::Finish(side))
                    );
                    assert!(covered(g, out, &scene.stack, &view));
                    tracks += 1;
                }
                BodyKind::MaskTop | BodyKind::MaskBottom | BodyKind::OpenLaminate => {
                    return Err(format!("{:?} without mask", g.kind).into());
                }
                _ => {}
            }
        }
        assert!(tracks > 0);
        let top = scene.stack.z(
            Layer::Top,
            scene.stack.copper(Layer::Top) + scene.stack.finish_mm(),
        ) + CONTACT_LIFT;
        assert!(
            !scene.shadows.top.is_empty(),
            "contact shadows without mask"
        );
        assert!(
            scene
                .shadows
                .top
                .iter()
                .all(|(p, _)| (f64::from(p[2]) - top).abs() < 1e-4)
        );
        Ok(())
    }

    /// Laminate a mask opening leaves bare is shaded: its film lies under
    /// nothing, while the laminate's own face lies under the mask.
    #[test]
    fn laminate_in_a_mask_opening_is_shaded() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let scene = demo_scene()?;
        let view = LayerView::default();
        let open: Vec<&Geometry> = scene
            .geometry
            .iter()
            .filter(|g| g.kind == BodyKind::OpenLaminate)
            .collect();
        assert!(!open.is_empty());
        for g in open {
            let out = if g.layer == Some(sparksmith_core::CopperLayer::Top) {
                Vec3::Z
            } else {
                -Vec3::Z
            };
            assert!(!covered(g, out, &scene.stack, &view));
            assert!(covered(g, -out, &scene.stack, &view), "its underside");
        }
        let substrate = scene
            .geometry
            .iter()
            .find(|g| g.kind == BodyKind::Substrate)
            .ok_or("no laminate")?;
        assert!(covered(substrate, Vec3::Z, &scene.stack, &view));
        Ok(())
    }

    /// A mask's underside lies on the laminate: the material stream leaves
    /// it out while the laminate is shown (drawn, its grazing coat shaded
    /// grey through the mask zoomed out), and keeps it in an x-ray view.
    #[test]
    fn a_mask_s_underside_stays_out_of_the_material_stream()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let scene = demo_scene()?;
        let mut x_ray = LayerView::default();
        x_ray.set_laminate(&scene.stack, false);
        let mut seen = 0;
        for g in &scene.geometry {
            let (under, over) = match g.kind {
                BodyKind::MaskTop => (-Vec3::Z, Vec3::Z),
                BodyKind::MaskBottom => (Vec3::Z, -Vec3::Z),
                _ => continue,
            };
            seen += 1;
            assert!(
                covered(g, under, &scene.stack, &LayerView::default()),
                "{:?}",
                g.kind
            );
            assert!(
                !covered(g, over, &scene.stack, &LayerView::default()),
                "{:?}",
                g.kind
            );
            assert!(!covered(g, under, &scene.stack, &x_ray), "{:?}", g.kind);
        }
        assert!(seen > 0);
        Ok(())
    }

    #[test]
    fn normals_are_unit_and_outward() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let scene = demo_scene()?;
        let word = |bytes: &[u8], at: usize| -> Option<f32> {
            bytes
                .get(at..at + 4)
                .and_then(|b| b.try_into().ok())
                .map(f32::from_le_bytes)
        };
        for vertex in scene.stream.tris.chunks_exact(TRI_SIZE) {
            let v: Vec<f32> = (0..6).filter_map(|i| word(vertex, 4 * i)).collect();
            assert_eq!(v.len(), 6);
            let n = &v[3..6];
            let length = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            assert!((length - 1.0).abs() < 1e-4, "{n:?}");
            assert!(v.iter().all(|x| x.is_finite()));
        }
        // Outward: every body encloses a positive volume and each
        // triangle's winding agrees with its vertex normals (solder fillets
        // are concave, so a centre test would not do).
        for g in &scene.geometry {
            assert!(g.mesh.measure().volume > 0.0, "{:?}", g.kind);
            for t in &g.mesh.triangles {
                let p = g.mesh.tri(t).ok_or("bad triangle")?;
                let face = (p[1] - p[0]).cross(p[2] - p[0]);
                for i in t {
                    let n = g.mesh.normals[*i as usize];
                    assert!(face.dot(n) > 0.0, "{:?}: {face:?} vs {n:?}", g.kind);
                }
            }
        }
        Ok(())
    }

    /// Each body's vertices in the material stream name its look's record:
    /// (base, metallic), (roughness, IOR, coat weight, coat roughness), (coat
    /// IOR, ...) and then its graph's uniforms, which hold the pattern's
    /// strength. Each pattern draws with its own shape. Masks carry their
    /// lacquer coat and orange peel, the laminate its weave, everything else
    /// neither.
    #[test]
    fn vertices_carry_each_body_s_coat_and_pattern() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let scene = demo_scene()?;
        let pcb = &scene.pcb;
        let stride = crate::pcb_renderer::scene::PCB_VERTEX_SIZE;
        let mut seen = std::collections::HashSet::new();
        let mut cursor = 0usize;
        for (_, g) in ordered(&scene.geometry)
            .into_iter()
            .filter(|(_, g)| streamed(g))
        {
            let look = look_graph::lower_look(g.surface, g.detail)?;
            let shaded = g
                .mesh
                .triangles
                .iter()
                .filter_map(|t| g.mesh.tri(t))
                .filter(|p| {
                    let face = (p[1] - p[0]).cross(p[2] - p[0]);
                    !covered(
                        g,
                        unit_direction(face).unwrap_or(Vec3::Z),
                        &scene.stack,
                        &LayerView::default(),
                    )
                })
                .count();
            let bytes = 3 * stride * shaded;
            let body = pcb
                .vertices
                .get(cursor..cursor + bytes)
                .ok_or("short stream")?;
            cursor += bytes;
            let Some(vertex) = body.chunks_exact(stride).next() else {
                continue;
            };
            let mat_idx = u32::from_le_bytes(vertex[24..28].try_into()?) as usize;
            let mat = pcb.materials.get(mat_idx).ok_or("missing material")?;
            let expected = crate::pcb_renderer::scene::PcbMaterial::calibrated(Some(g.kind), &look);
            let packed = mat.uniform_f32();
            assert_eq!(packed[3], g.surface.metallic() as f32, "{:?}", g.kind);
            match g.surface.clear_coat() {
                Some(_) => {
                    assert_eq!(packed[6], 1.0, "{:?}", g.kind);
                    assert!((packed[8] - 1.52).abs() < 1e-3, "{:?}", g.kind);
                    assert_eq!(packed[5], 1.0, "the body under the coat has IOR 1");
                }
                None => assert_eq!(packed[6], 0.0, "{:?}", g.kind),
            }
            assert_eq!(mat.pattern_id, expected.pattern_id, "{:?}", g.kind);
            assert_eq!(packed, expected.uniform_f32(), "{:?}", g.kind);
            seen.insert((g.kind, g.detail.pattern));
        }
        use sparksmith_solidcraft::material::Pattern;
        assert!(seen.contains(&(BodyKind::Substrate, Pattern::Weave)));
        assert!(seen.contains(&(BodyKind::MaskTop, Pattern::MaskPeelOverWeave)));
        assert!(seen.contains(&(BodyKind::MaskCap, Pattern::MaskPeel)));
        assert!(seen.contains(&(BodyKind::PadFinish, Pattern::None)));
        Ok(())
    }

    /// Placed bodies join the material stream, one copy a placement, so their
    /// metal reflects the studio like the rest of the board.
    #[test]
    fn every_body_is_shaded_by_the_stream_or_from_its_shared_triangles()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let scene = demo_scene()?;
        let vertices = scene.pcb.vertices.len() / crate::pcb_renderer::scene::PCB_VERTEX_SIZE;
        let view = LayerView::default();
        let in_stream = |g: &&Geometry| streamed(g) || stream_shaded(g, &scene.stack);
        let triangles: usize = scene
            .geometry
            .iter()
            .filter(in_stream)
            .map(|g| {
                let place = g.place.unwrap_or(Place::IDENTITY);
                g.mesh
                    .triangles
                    .iter()
                    .filter_map(|t| g.mesh.tri(t))
                    .filter(|p| {
                        let face = (p[1] - p[0]).cross(p[2] - p[0]);
                        let face = unit_direction(face).unwrap_or(Vec3::Z);
                        !covered(
                            g,
                            unit_direction(place.vector(face)).unwrap_or(face),
                            &scene.stack,
                            &view,
                        )
                    })
                    .count()
            })
            .sum();
        assert_eq!(vertices, 3 * triangles);
        // A mask's own faces are drawn; the laminate's faces under it are not.
        assert!(triangles > 0);
        // The rest: one look per group of placements, all of them in it.
        let placed: usize = scene.instanced.iter().map(|i| i.mesh.count()).sum();
        assert!(placed > 0);
        for group in &scene.instanced {
            for g in group.bodies.iter().filter_map(|i| scene.geometry.get(*i)) {
                assert_eq!(
                    group.look.is_some(),
                    !stream_shaded(g, &scene.stack),
                    "{:?}",
                    g.kind
                );
            }
        }
        Ok(())
    }

    #[test]
    fn oversized_models_are_refused() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let model = sparksmith_solidcraft::project::build(Engine::demo()?.project())?;
        let mut geometry = model.geometry;
        let one = geometry
            .iter()
            .find(|g| streamed(g))
            .cloned()
            .ok_or("no geometry")?;
        let per_copy = one.mesh.triangles.len() * 3 * TRI_SIZE;
        let copies = MAX_PBR_BYTES / per_copy.max(1) + 1;
        geometry.extend(std::iter::repeat_n(one, copies));
        assert!(build(geometry, &model.stack).is_err());
        Ok(())
    }

    #[test]
    fn shadows_ring_the_board_and_every_package() -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let scene = demo_scene()?;
        // Three ring bands of 48 segments; the centre band is a fan.
        assert_eq!(scene.shadows.ground.len(), GROUND_SEGMENTS * (3 + 6 + 6));
        let per_body = {
            let ring = 4 * (CORNER_STEPS + 1);
            3 * ring + (CONTACT_RINGS.len() - 1) * 6 * ring
        };
        // One shadow per package, however many bodies its model has.
        let packages = package_bodies(&scene.geometry).len();
        assert_eq!(packages, 2);
        assert_eq!(
            scene.shadows.top.len() + scene.shadows.bottom.len(),
            packages * per_body
        );
        // On the mask over copper (a track, a pour), the highest outer
        // film, so no mask face hides it.
        use sparksmith_core::Layer;
        let stack = &scene.stack;
        let crown = stack.z(Layer::Top, stack.copper(Layer::Top) + stack.mask_mm()) as f32;
        let films = scene
            .geometry
            .iter()
            .filter(|g| matches!(g.kind, BodyKind::MaskTop | BodyKind::MaskCap))
            .map(|g| g.max[2] as f32)
            .fold(f32::MIN, f32::max);
        assert!(films > f32::MIN, "no mask");
        assert!(scene.shadows.top.iter().all(|(p, w)| {
            (p[2] - crown - CONTACT_LIFT as f32).abs() < 1e-4
                && p[2] > films
                && (0.0..=1.0).contains(w)
        }));
        Ok(())
    }

    /// The demo board with a marking on every placed instance: its built
    /// geometry plus the decals, as the model worker appends them.
    fn marked_scene() -> Result<(ModelScene, usize), Box<dyn std::error::Error>> {
        use sparksmith_core::library::marking::{Finish, LaidElement, LaidText, MarkingLayout};
        use sparksmith_solidcraft::marking::{DecalCache, board};
        let project = demo_project()?;
        let model = sparksmith_solidcraft::project::build(&project)?;
        let layouts = project
            .placements
            .iter()
            .map(|p| {
                let layout = MarkingLayout {
                    elements: vec![LaidElement::Text(LaidText {
                        text: "103".into(),
                        height_mm: 0.3,
                        origin: [0.0, 0.0],
                    })],
                    finish: Finish::LaserEtch,
                    ..MarkingLayout::default()
                };
                (p.instance, layout)
            })
            .collect();
        let decals = board::board_decals(
            &project,
            &model.geometry,
            &model.sources,
            &layouts,
            &mut DecalCache::default(),
        );
        let count = decals.len();
        let mut geometry = model.geometry;
        geometry.extend(decals);
        Ok((build(geometry, &model.stack)?, count))
    }

    /// PCB 3D: decals are drawn as their own Markings meshes, after every
    /// body they lie on (the material stream draws the later surface where
    /// both pass its depth test, so a marking drawn first vanished at any
    /// tilt); the Markings toggle or hiding the bodies drops them, nothing
    /// rebuilt; they take their finish's look and highlight with their
    /// instance.
    #[test]
    fn marking_decals_draw_and_hide_with_the_component_bodies()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        use sparksmith_solidcraft::marking::{board::DECAL_KIND, finish_surface};
        let (scene, count) = marked_scene()?;
        assert!(count >= 2, "{count}");
        let plain = demo_scene()?;
        let decals: Vec<&Geometry> = scene.geometry[plain.geometry.len()..].iter().collect();
        assert_eq!(decals.len(), count);
        let triangles: usize = decals.iter().map(|g| g.mesh.triangles.len()).sum();
        // The decals are exactly the Markings meshes, each with its look;
        // the stream is unchanged.
        let markings: Vec<&Instanced> = scene
            .instanced
            .iter()
            .filter(|i| i.layer == ViewLayer::Markings)
            .collect();
        let drawn: usize = markings.iter().map(|i| i.mesh.tris.indices.len() / 3).sum();
        assert_eq!(drawn, triangles);
        assert!(markings.iter().all(|i| i.look.is_some()));
        assert_eq!(scene.stream.tris, plain.stream.tris);
        let last_body = scene
            .instanced
            .iter()
            .rposition(|i| i.layer == ViewLayer::Bodies)
            .ok_or("no body meshes")?;
        let first_marking = scene
            .instanced
            .iter()
            .position(|i| i.layer == ViewLayer::Markings)
            .ok_or("no marking meshes")?;
        assert!(first_marking > last_body, "markings draw after the bodies");
        let laser = finish_surface(sparksmith_core::library::marking::Finish::LaserEtch)?;
        for g in &decals {
            assert_eq!(g.kind, DECAL_KIND);
            assert_eq!(g.surface.base_color(), laser.base_color());
            assert!(scene.highlight.iter().any(|(item, layer, _)| {
                Some(*item) == g.item && *layer == ViewLayer::Markings
            }));
        }
        // Hiding the bodies drops the decals too, and the Markings toggle
        // drops only them; shadows are unchanged.
        for hidden in [ViewLayer::Bodies, ViewLayer::Markings] {
            let mut view = LayerView::default();
            view.set(hidden, false);
            let (marked, _, _) = pack(&scene.geometry, &[], &view, &scene.stack)?;
            let (unmarked, _, _) = pack(&plain.geometry, &[], &view, &plain.stack)?;
            assert_eq!(marked.tris, unmarked.tris, "{hidden:?}");
            let mut kept = scene.stream.tris.clone();
            keep_visible(&mut kept, &scene.runs, &view);
            assert_eq!(kept, marked.tris, "{hidden:?}: kept without a repack");
        }
        assert_eq!(scene.shadows.top.len(), plain.shadows.top.len());
        Ok(())
    }

    #[test]
    fn highlight_blocks_are_flat_one_per_item_and_segment() -> Result<(), Box<dyn std::error::Error>>
    {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let scene = demo_scene()?;
        for (item, segment, _) in &scene.highlight {
            let same = scene
                .highlight
                .iter()
                .filter(|(i, s, _)| i == item && s == segment)
                .count();
            assert_eq!(same, 1);
            assert!(
                scene
                    .geometry
                    .iter()
                    .any(|g| g.item == Some(*item) && ViewLayer::of_body(g) == *segment)
            );
        }
        // Tracks' mask caps sit on the mask layer but still highlight with
        // their track.
        assert!(
            scene
                .highlight
                .iter()
                .any(|(_, s, _)| matches!(s, ViewLayer::Mask(_)))
        );
        Ok(())
    }

    /// The showcase (four layers) and its live model's scene, its flat
    /// bodies meshed as the 3D view draws them.
    fn showcase_live() -> Result<(sparksmith_core::Project, ModelScene), Box<dyn std::error::Error>>
    {
        use sparksmith_solidcraft::models::imported::SourceCache;
        use sparksmith_solidcraft::project::{Flat, build_flat};
        let project = Engine::showcase()?.project().clone();
        let model = build_flat(&project, &SourceCache::default(), None, Flat::Meshed)?;
        let scene = build(model.geometry, &model.stack)?;
        Ok((project, scene))
    }

    /// The stack peels one layer at a time: hiding any one toggle of the
    /// popover leaves out exactly that layer's bodies, from the draw lists
    /// and from the material stream alike, and every copper layer and
    /// every dielectric has bodies of its own (a dielectric its slabs and
    /// its slice of the routed edge). Peeled from the top down to an inner
    /// foil, a ray straight down onto one of its tracks meets that foil's
    /// copper first; peeled through the foil, the dielectric under it.
    #[test]
    fn peeling_each_layer_hides_exactly_that_layers_bodies()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        use sparksmith_solidcraft::material::BodyKind;
        use sparksmith_solidcraft::scene::Geometry;
        let (project, scene) = showcase_live()?;
        let stack = &scene.stack;
        let layers = ViewLayer::stack(stack);
        let dielectrics = stack.dielectrics().len();
        assert_eq!(dielectrics, project.stackup.dielectrics.len());
        assert!(dielectrics >= 3, "the showcase has inner dielectrics");
        assert!(
            scene
                .geometry
                .iter()
                .all(|g| ViewLayer::of_body(g) != ViewLayer::Substrate),
            "every laminate body is filed under its dielectric"
        );
        for index in 0..dielectrics {
            let has = |kind: BodyKind| {
                scene.geometry.iter().any(|g| {
                    g.kind == kind && ViewLayer::of_body(g) == ViewLayer::Dielectric(index)
                })
            };
            assert!(has(BodyKind::Substrate), "dielectric {index}: a slab");
            assert!(
                has(BodyKind::EdgeDielectric),
                "dielectric {index}: an edge band"
            );
        }
        for layer in &layers {
            let mut view = LayerView::default();
            view.set(*layer, false);
            let mut hidden = 0;
            for g in &scene.geometry {
                let body = ViewLayer::of_body(g);
                let own =
                    body == *layer || (*layer == ViewLayer::Bodies && body == ViewLayer::Markings);
                assert_eq!(
                    !view.shows(g),
                    own,
                    "{layer:?}: {:?} on {:?} in {:?}",
                    g.kind,
                    g.layer,
                    g.dielectric
                );
                hidden += usize::from(own);
            }
            if matches!(layer, ViewLayer::Copper(_) | ViewLayer::Dielectric(_)) {
                assert!(hidden > 0, "{layer:?} has bodies");
            }
            let (_, _, runs) = pack(&scene.geometry, &[], &view, stack)?;
            let packed: std::collections::BTreeSet<ViewLayer> =
                runs.iter().map(|(l, _)| *l).collect();
            let expected: std::collections::BTreeSet<ViewLayer> = scene
                .runs
                .iter()
                .map(|(l, _)| *l)
                .filter(|l| view.draws(*l))
                .collect();
            assert_eq!(packed, expected, "{layer:?}");
            assert!(!packed.contains(layer), "{layer:?}");
        }
        let first = |view: &LayerView, at: [f64; 2]| -> Option<&Geometry> {
            scene
                .geometry
                .iter()
                .filter(|g| view.shows(g))
                .filter_map(|g| {
                    g.raycast(Vec3::new(at[0], at[1], 10.0), Vec3::new(0.0, 0.0, -1.0))
                        .map(|(t, _)| (t, g))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, g)| g)
        };
        let mut view = LayerView::default();
        let mut inner = 0;
        for layer in &layers {
            if let ViewLayer::Copper(copper) = *layer
                && copper.side().is_none()
            {
                let track = project
                    .tracks
                    .iter()
                    .find(|t| t.layer == copper)
                    .ok_or("an inner track")?;
                let start = track.start_mm();
                let end = track.end_mm();
                let mid = [(start[0] + end[0]) / 2.0, (start[1] + end[1]) / 2.0];
                let hit = first(&view, mid).ok_or("the ray met nothing")?;
                assert_eq!(ViewLayer::of_body(hit), *layer, "{:?}", hit.kind);
                let mut through = view.clone();
                through.set(*layer, false);
                let under = first(&through, mid).ok_or("the ray met nothing")?;
                let dielectric = stack.dielectric_of(copper).ok_or("no dielectric")?;
                assert_eq!(
                    ViewLayer::of_body(under),
                    ViewLayer::Dielectric(dielectric),
                    "{:?}",
                    under.kind
                );
                inner += 1;
            }
            view.set(*layer, false);
        }
        assert_eq!(inner, project.stackup.layers().len() - 2);
        Ok(())
    }

    #[test]
    fn instanced_mesh_keys_are_stable_and_content_derived_across_rebuilds()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let model = sparksmith_solidcraft::project::build(&demo_project()?)?;
        let first = instance_bodies(&model.geometry)?;
        let second = instance_bodies(&model.geometry)?;
        assert!(!first.is_empty());
        let first_keys: std::collections::BTreeSet<u64> =
            first.iter().map(|i| i.mesh.key).collect();
        let second_keys: std::collections::BTreeSet<u64> =
            second.iter().map(|i| i.mesh.key).collect();
        assert_eq!(
            first_keys, second_keys,
            "identical geometry must keep stable content-derived InstancedMesh keys for GPU reuse"
        );
        // Changing a body's vertices must change its content-derived key.
        let mut modified = model.geometry.clone();
        let target = modified
            .iter_mut()
            .find(|g| !streamed(g) && !g.mesh.positions.is_empty())
            .ok_or("no instanced body")?;
        let mut mesh = (*target.mesh).clone();
        mesh.positions[0].x += 0.25;
        target.mesh = Arc::new(mesh);
        let third = instance_bodies(&modified)?;
        let third_keys: std::collections::BTreeSet<u64> =
            third.iter().map(|i| i.mesh.key).collect();
        assert_ne!(
            first_keys, third_keys,
            "modified mesh geometry must get a distinct content-derived key"
        );
        Ok(())
    }

    #[test]
    fn incremental_build_reuses_unchanged_keys_chunks_and_dirty_diffs_instances()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut project = via_project(40)?;
        let sources = sparksmith_solidcraft::models::imported::SourceCache::default();
        let model_a = sparksmith_solidcraft::project::build_flat(
            &project,
            &sources,
            None,
            sparksmith_solidcraft::project::Flat::Meshed,
        )?;
        let mut cache = PackedMeshCache::default();
        let scene_a = build_with(model_a.geometry.clone(), &model_a.stack, &mut cache)?;
        assert!(scene_a.stats.meshes_indexed > 0);
        assert!(scene_a.stats.chunks_packed > 0);
        let keys_a: std::collections::BTreeSet<u64> =
            scene_a.instanced.iter().map(|i| i.mesh.key).collect();

        // Move one via slightly: all shared via meshes keep their exact keys,
        // unchanged copper chunks are reused, and only that via's instance
        // slots are dirty-patched in place.
        project.vias[10].position.x_nm = project.vias[10]
            .position
            .x_nm
            .checked_add(sparksmith_core::units::Nm::from_mm_f64_rounded(0.15)?)?;
        let (model_b, how) =
            sparksmith_solidcraft::project::update(model_a, &project, &sources, None)?;
        assert_eq!(how, sparksmith_solidcraft::project::Rebuilt::InPlace);
        let scene_b = build_with(model_b.geometry, &model_b.stack, &mut cache)?;
        let keys_b: std::collections::BTreeSet<u64> =
            scene_b.instanced.iter().map(|i| i.mesh.key).collect();
        assert_eq!(
            keys_a, keys_b,
            "moving one via must preserve all shared definition InstancedMesh keys"
        );
        assert!(
            scene_b.stats.meshes_reused > 0,
            "expected reused indexed meshes: {:?}",
            scene_b.stats
        );
        assert!(
            scene_b.stats.chunks_reused > 0,
            "expected reused (ViewLayer, ChunkKey) chunks: {:?}",
            scene_b.stats
        );
        assert!(
            scene_b.stats.instances_reused > scene_b.stats.instances_patched * 10,
            "expected >90% instance slots reused via dirty-diffing: {:?}",
            scene_b.stats
        );
        Ok(())
    }

    #[test]
    fn ten_thousand_via_incremental_edit_patches_only_dirty_via_instances()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let model = sparksmith_solidcraft::project::build(&via_project(2)?)?;
        let mut geometry = model.geometry;
        let via = geometry
            .iter()
            .find(|g| is_via(g.kind))
            .and_then(|g| g.item)
            .ok_or("no via")?;
        let bodies: Vec<Geometry> = geometry
            .iter()
            .filter(|g| g.item == Some(via) && g.place.is_some())
            .cloned()
            .collect();
        geometry.retain(|g| g.item != Some(via) || g.place.is_none());
        geometry.retain(|g| !is_via(g.kind));
        let vias = 10_000usize;
        let first_via_geom = geometry.len();
        for k in 0..vias {
            let shift = Place([
                [1.0, 0.0, 0.0, (k % 100) as f64 * 1.27],
                [0.0, 1.0, 0.0, (k / 100) as f64 * 1.27],
                [0.0, 0.0, 1.0, 0.0],
            ]);
            for b in &bodies {
                let place = b.place.ok_or("unplaced")?;
                let moved = |p: [f64; 3]| [p[0] + shift.0[0][3], p[1] + shift.0[1][3], p[2]];
                geometry.push(Geometry {
                    item: Some(1_000_000 + k as u64),
                    place: Some(shift.then(&place)),
                    min: moved(b.min),
                    max: moved(b.max),
                    ..b.clone()
                });
            }
        }
        let stack = crate::test_stack()?;
        let mut cache = PackedMeshCache::default();
        let t0 = std::time::Instant::now();
        let scene_a = build_with(geometry.clone(), &stack, &mut cache)?;
        let cold_ms = t0.elapsed().as_secs_f64() * 1e3;

        // Move a single via (#5000) in place.
        let moved_start = first_via_geom + 5000 * bodies.len();
        for g in &mut geometry[moved_start..moved_start + bodies.len()] {
            if let Some(mut place) = g.place {
                place.0[0][3] += 0.2;
                g.place = Some(place);
            }
            g.min[0] += 0.2;
            g.max[0] += 0.2;
        }
        let t1 = std::time::Instant::now();
        let scene_b = build_with(geometry, &stack, &mut cache)?;
        let edit_ms = t1.elapsed().as_secs_f64() * 1e3;

        let keys_a: Vec<u64> = scene_a.instanced.iter().map(|i| i.mesh.key).collect();
        let keys_b: Vec<u64> = scene_b.instanced.iter().map(|i| i.mesh.key).collect();
        assert_eq!(
            keys_a, keys_b,
            "all 10k-via mesh keys preserved on 1-via edit"
        );
        assert_eq!(scene_b.stats.meshes_indexed, 0, "zero meshes re-indexed");
        assert_eq!(scene_b.stats.chunks_packed, 0, "zero chunks repacked");
        assert_eq!(
            scene_b.stats.instances_patched,
            bodies.len(),
            "only the 1 moved via's {} instance slots should be patched",
            bodies.len()
        );
        assert!(
            scene_b.stats.instances_reused >= (vias - 1) * bodies.len(),
            "all 9,999 untouched vias reused"
        );
        eprintln!(
            "10k-via ModelScene: cold {cold_ms:.2} ms | 1-via edit {edit_ms:.2} ms (reused {} instances, patched {})",
            scene_b.stats.instances_reused, scene_b.stats.instances_patched
        );
        Ok(())
    }

    /// 10,000+ mixed open & tented vias (barrels, annular rings, drill bores,
    /// solder-mask domes) deduplicated by content key even across separate
    /// `Arc<Mesh>` allocations stay comfortably far below `MAX_INSTANCED_BYTES`,
    /// keep `PcbScene` shading intact, and remain accurately pickable via `pick_grid`.
    #[test]
    fn ten_thousand_mixed_vias_stay_well_below_instanced_budget_and_pick()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let model = sparksmith_solidcraft::project::build(&via_project(4)?)?;
        let mut geometry = model.geometry;
        let sample_vias: Vec<u64> = geometry
            .iter()
            .filter(|g| is_via(g.kind))
            .filter_map(|g| g.item)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .take(2)
            .collect();
        assert_eq!(sample_vias.len(), 2, "open + tented via templates");
        let templates: Vec<Vec<Geometry>> = sample_vias
            .iter()
            .map(|&id| {
                geometry
                    .iter()
                    .filter(|g| g.item == Some(id) && g.place.is_some())
                    .cloned()
                    .collect()
            })
            .collect();
        geometry.retain(|g| !is_via(g.kind) && g.item.is_none_or(|id| !sample_vias.contains(&id)));

        let vias = 10_240usize;
        for k in 0..vias {
            let tpl = &templates[k % templates.len()];
            let dx = (k % 128) as f64 * 1.0;
            let dy = (k / 128) as f64 * 1.0;
            let shift = Place([
                [1.0, 0.0, 0.0, dx],
                [0.0, 1.0, 0.0, dy],
                [0.0, 0.0, 1.0, 0.0],
            ]);
            for b in tpl {
                let place = b.place.ok_or("unplaced via template")?;
                // Deliberately clone the underlying `Mesh` into a fresh `Arc` every
                // 1000 vias to prove content-key deduplication avoids duplicate GPU meshes.
                let mesh = if k % 1000 == 0 {
                    Arc::new((*b.mesh).clone())
                } else {
                    Arc::clone(&b.mesh)
                };
                geometry.push(Geometry {
                    item: Some(2_000_000 + k as u64),
                    mesh,
                    place: Some(shift.then(&place)),
                    min: [b.min[0] + dx, b.min[1] + dy, b.min[2]],
                    max: [b.max[0] + dx, b.max[1] + dy, b.max[2]],
                    ..b.clone()
                });
            }
        }

        let scene = build(geometry, &crate::test_stack()?)?;
        let mut unique_shared = std::collections::HashSet::new();
        let mut mesh_bytes = 0usize;
        let mut placement_bytes = 0usize;
        for inst in &scene.instanced {
            placement_bytes += inst.mesh.instances.len();
            for t in std::iter::once(&inst.mesh.tris).chain(inst.mesh.levels.iter().map(|(t, _)| t))
            {
                if unique_shared.insert(Arc::as_ptr(t) as usize) {
                    mesh_bytes += gpu_bytes(t);
                }
            }
        }
        let total_instanced = mesh_bytes + placement_bytes;
        eprintln!(
            "10,240 mixed vias: {} instanced groups | meshes {:.2} MiB + placements {:.2} MiB = {:.2} MiB (budget {:.0} MiB) | pcb stream {:.2} MiB",
            scene.instanced.len(),
            mesh_bytes as f64 / (1024.0 * 1024.0),
            placement_bytes as f64 / (1024.0 * 1024.0),
            total_instanced as f64 / (1024.0 * 1024.0),
            MAX_INSTANCED_BYTES as f64 / (1024.0 * 1024.0),
            scene.pcb.stream_bytes() as f64 / (1024.0 * 1024.0),
        );
        assert!(
            total_instanced < MAX_INSTANCED_BYTES / 16,
            "10k+ vias should sit far below MAX_INSTANCED_BYTES: {total_instanced} B vs {MAX_INSTANCED_BYTES} B"
        );
        assert!(
            mesh_bytes < 2 << 20,
            "content-deduplicated via meshes should be < 2 MiB, got {mesh_bytes} B"
        );
        assert!(
            scene.copper_relief.is_enabled(),
            "10k-via board generates blurred copper-height relief map"
        );
        // Verify pick_grid locates a specific via (#7777) in O(1) candidates.
        let target_id = 2_000_000 + 7777u64;
        let target_geom = scene
            .geometry
            .iter()
            .find(|g| g.item == Some(target_id))
            .ok_or("target via missing")?;
        let query = Bounds {
            min: [target_geom.min[0], target_geom.min[1]],
            max: [target_geom.max[0], target_geom.max[1]],
        };
        let mut hits = Vec::new();
        scene.pick_grid.near(&query, 0.05, &mut hits);
        assert!(
            hits.iter()
                .any(|&idx| scene.geometry.get(idx).and_then(|g| g.item) == Some(target_id)),
            "pick_grid must locate via {target_id}"
        );
        Ok(())
    }

    #[test]
    fn assembly_material_mapping_covers_ffc_harness_b2b_and_translucent_shells()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_assembly::AssemblyMaterialKind as M;

        let kapton = assembly_material_look(&M::KaptonPolyimide)?;
        assert_eq!(kapton.role, "ffc");
        assert!(kapton.surface.base_color().x > kapton.surface.base_color().z);
        assert!(
            (kapton.opacity - 0.68).abs() < 1e-5,
            "Kapton polyimide must render semi-translucent amber (0.68) so embedded copper traces read through"
        );

        let copper = assembly_material_look(&M::CopperTrace)?;
        assert_eq!(copper.role, "ffc");
        assert_eq!(copper.kind, BodyKind::CopperTrack);

        let gold = assembly_material_look(&M::GoldContact)?;
        assert_eq!(gold.kind, BodyKind::PadFinish);

        let stiffener = assembly_material_look(&M::Stiffener)?;
        assert_eq!(stiffener.role, "stiffener");

        let red = assembly_material_look(&M::WireInsulation {
            color: "RED".into(),
        })?;
        let blu = assembly_material_look(&M::WireInsulation {
            color: "BLU".into(),
        })?;
        assert_eq!(red.role, "harness");
        assert!(red.surface.base_color().x > blu.surface.base_color().x);
        assert!(blu.surface.base_color().z > red.surface.base_color().z);

        let conn = assembly_material_look(&M::ConnectorBody)?;
        assert_eq!(conn.role, "b2b");
        let pin = assembly_material_look(&M::PinMetal)?;
        assert_eq!(pin.kind, BodyKind::ModelLead);

        assert!(mechanical_shell_look(0.60, MechanicalDisplayMode::Hidden)?.is_none());
        let solid_shell =
            mechanical_shell_look(0.60, MechanicalDisplayMode::Solid)?.ok_or("solid shell")?;
        assert!((solid_shell.opacity - 1.0).abs() < 1e-5);
        let xray_shell =
            mechanical_shell_look(0.60, MechanicalDisplayMode::XRay)?.ok_or("xray shell")?;
        assert!(xray_shell.opacity <= 0.25);
        Ok(())
    }

    #[test]
    fn compose_assembly_scene_reuses_cached_meshes_on_transform_repack_and_emits_translucent_shells()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let board_mesh = build_box_mesh([0.0, 0.0, 0.0], [30.0, 20.0, 1.6]);
        let board_geom = vec![Geometry {
            item: Some(1),
            kind: BodyKind::Substrate,
            layer: None,
            dielectric: None,
            surface: OpaqueSurface::new(Vec3::new(0.1, 0.4, 0.2), 0.0, 0.4, 1.5)?,
            detail: sparksmith_solidcraft::material::Detail::NONE,
            mesh: Arc::clone(&board_mesh),
            place: None,
            volume: sparksmith_solidcraft::scene::Volume::known(960.0),
            min: [0.0, 0.0, 0.0],
            max: [30.0, 20.0, 1.6],
        }];
        let ffc_part = sparksmith_assembly::AssemblyMeshPart {
            name: "ffc1_polyimide".into(),
            material: sparksmith_assembly::AssemblyMaterialKind::KaptonPolyimide,
            conductor: None,
            positions_mm: vec![
                [0.0, 0.0, 2.0],
                [10.0, 0.0, 2.0],
                [10.0, 5.0, 2.0],
                [0.0, 5.0, 2.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        };
        let shell_mesh = build_box_mesh([-2.0, -2.0, -2.0], [32.0, 22.0, 12.0]);

        let mut cache = PackedMeshCache::default();
        let first = compose_assembly_scene(
            &[AssemblyBoardSlice {
                geometry: &board_geom,
                place: Place::IDENTITY,
                board_pick_id: 100,
                pick_offset: 1_000,
                dimmed: false,
            }],
            &[AssemblyInterconnectSlice {
                part: &ffc_part,
                pick_id: 200,
                place: None,
            }],
            &[AssemblyMechanicalSlice {
                mesh: &shell_mesh,
                place: Place::IDENTITY,
                pick_id: 300,
                default_opacity: 0.35,
                mode: MechanicalDisplayMode::XRay,
            }],
            &mut cache,
        )?;
        assert!(!first.instanced.is_empty());
        assert_eq!(
            first.translucent.len(),
            2,
            "both translucent Kapton polyimide and translucent mechanical shell must be tracked"
        );
        assert!(
            !first.stream.trans.is_empty(),
            "translucent Kapton and mechanical shell must emit back-to-front translucent triangles"
        );
        assert!(first.bounds.max.z >= 11.9);

        // Second repack with moved board (gizmo drag / explode): zero mesh re-indexing!
        let moved = compose_assembly_scene(
            &[AssemblyBoardSlice {
                geometry: &board_geom,
                place: Place::translation([15.0, 0.0, 10.0]),
                board_pick_id: 100,
                pick_offset: 1_000,
                dimmed: false,
            }],
            &[AssemblyInterconnectSlice {
                part: &ffc_part,
                pick_id: 200,
                place: None,
            }],
            &[AssemblyMechanicalSlice {
                mesh: &shell_mesh,
                place: Place::IDENTITY,
                pick_id: 300,
                default_opacity: 0.35,
                mode: MechanicalDisplayMode::XRay,
            }],
            &mut cache,
        )?;
        assert!(
            moved.stats.meshes_reused >= 1,
            "transform-only repack must reuse cached board mesh"
        );
        assert!(moved.bounds.max.x >= 44.9);
        Ok(())
    }

    #[test]
    fn compose_assembly_scene_preserves_per_copper_and_per_conductor_pick_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let make_geom = |item: Option<u64>, kind: BodyKind, x0: f64| -> Result<Geometry, String> {
            let mesh = build_box_mesh([x0, 0.0, 0.0], [x0 + 5.0, 2.0, 0.5]);
            Ok(Geometry {
                item,
                kind,
                layer: None,
                dielectric: None,
                surface: OpaqueSurface::new(Vec3::new(0.8, 0.5, 0.2), 0.9, 0.25, 1.5)
                    .map_err(|e| e.to_string())?,
                detail: sparksmith_solidcraft::material::Detail::NONE,
                mesh,
                place: None,
                volume: sparksmith_solidcraft::scene::Volume::known(5.0),
                min: [x0, 0.0, 0.0],
                max: [x0 + 5.0, 2.0, 0.5],
            })
        };
        let board_a = vec![
            make_geom(None, BodyKind::Substrate, 0.0)?,
            make_geom(Some(11), BodyKind::CopperTrack, 1.0)?,
            make_geom(Some(12), BodyKind::PadFinish, 8.0)?,
        ];
        let board_b = vec![
            make_geom(None, BodyKind::Substrate, 0.0)?,
            make_geom(Some(11), BodyKind::CopperTrack, 1.0)?,
        ];
        let ffc_kapton = sparksmith_assembly::AssemblyMeshPart {
            name: "ffc1_kapton".into(),
            material: sparksmith_assembly::AssemblyMaterialKind::KaptonPolyimide,
            conductor: None,
            positions_mm: vec![
                [0.0, 0.0, 2.0],
                [10.0, 0.0, 2.0],
                [10.0, 4.0, 2.0],
                [0.0, 4.0, 2.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        };
        let ffc_pin1 = sparksmith_assembly::AssemblyMeshPart {
            name: "ffc1_pin1_cu".into(),
            material: sparksmith_assembly::AssemblyMaterialKind::CopperTrace,
            conductor: Some(sparksmith_assembly::AssemblyConductorRef {
                connection_id: "ffc1".into(),
                pin_a: 1,
                pin_b: 1,
                wire_id: None,
            }),
            positions_mm: vec![
                [0.0, 0.5, 2.05],
                [10.0, 0.5, 2.05],
                [10.0, 0.8, 2.05],
                [0.0, 0.8, 2.05],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        };
        let ffc_pin2 = sparksmith_assembly::AssemblyMeshPart {
            name: "ffc1_pin2_cu".into(),
            material: sparksmith_assembly::AssemblyMaterialKind::CopperTrace,
            conductor: Some(sparksmith_assembly::AssemblyConductorRef {
                connection_id: "ffc1".into(),
                pin_a: 2,
                pin_b: 2,
                wire_id: None,
            }),
            positions_mm: vec![
                [0.0, 1.5, 2.05],
                [10.0, 1.5, 2.05],
                [10.0, 1.8, 2.05],
                [0.0, 1.8, 2.05],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
        };

        let mut cache = PackedMeshCache::default();
        let scene = compose_assembly_scene(
            &[
                AssemblyBoardSlice {
                    geometry: &board_a,
                    place: Place::IDENTITY,
                    board_pick_id: 100,
                    pick_offset: 1_000,
                    dimmed: false,
                },
                AssemblyBoardSlice {
                    geometry: &board_b,
                    place: Place::translation([0.0, 0.0, 10.0]),
                    board_pick_id: 200,
                    pick_offset: 2_000,
                    dimmed: false,
                },
            ],
            &[
                AssemblyInterconnectSlice {
                    part: &ffc_kapton,
                    pick_id: 3_001,
                    place: None,
                },
                AssemblyInterconnectSlice {
                    part: &ffc_pin1,
                    pick_id: 3_002,
                    place: None,
                },
                AssemblyInterconnectSlice {
                    part: &ffc_pin2,
                    pick_id: 3_003,
                    place: None,
                },
            ],
            &[],
            &mut cache,
        )?;

        let picks: std::collections::BTreeSet<u64> =
            scene.geometry.iter().filter_map(|g| g.item).collect();
        // Board A: substrate 100, track 1011, pad 1012
        // Board B: substrate 200, track 2011 (disjoint from Board A's local 11!)
        // FFC: Kapton 3001 (translucent), pin 1 copper 3002, pin 2 copper 3003
        for expected in [100, 1_011, 1_012, 200, 2_011, 3_001, 3_002, 3_003] {
            assert!(
                picks.contains(&expected),
                "missing expected pick id {expected} in {picks:?}"
            );
        }
        assert_eq!(scene.translucent.len(), 1);
        assert_eq!(scene.translucent[0].item, Some(3_001));
        // Opaque bodies come first so `Instanced::bodies` indices match `scene.geometry`.
        assert_eq!(scene.opaque_pick_count, 7);
        for inst in &scene.instanced {
            for &bi in &inst.bodies {
                assert!(bi < scene.opaque_pick_count);
                assert!(scene.geometry.get(bi).is_some());
            }
        }
        // Follow-the-Net fade keeps translucent Kapton translucent (not opaque or dropped).
        let fade = Fade::new([1_011, 3_002, 2_011]).ok_or("fade")?;
        let mut faded_stream = GpuScene::default();
        pack_translucent_bodies(&mut faded_stream, &scene.translucent, None, Some(&fade));
        assert!(!faded_stream.trans.is_empty());
        Ok(())
    }

    #[test]
    fn build_with_shells_supports_hidden_xray_solid_without_expanding_board_bounds()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let stack = Stack::none()?;
        let pcb_mesh = build_box_mesh([0.0, 0.0, 0.0], [20.0, 15.0, 1.6]);
        let pcb_geom = vec![Geometry {
            item: Some(1),
            kind: BodyKind::Substrate,
            layer: None,
            dielectric: None,
            surface: OpaqueSurface::new(Vec3::new(0.1, 0.4, 0.2), 0.0, 0.4, 1.5)?,
            detail: sparksmith_solidcraft::material::Detail::NONE,
            mesh: pcb_mesh,
            place: None,
            volume: sparksmith_solidcraft::scene::Volume::known(480.0),
            min: [0.0, 0.0, 0.0],
            max: [20.0, 15.0, 1.6],
        }];
        let huge_shell = build_box_mesh([-50.0, -50.0, -20.0], [100.0, 90.0, 60.0]);
        let mut cache = PackedMeshCache::default();

        let hidden = build_with_shells(
            pcb_geom.clone(),
            &[AssemblyMechanicalSlice {
                mesh: &huge_shell,
                place: Place::IDENTITY,
                pick_id: 999,
                default_opacity: 0.35,
                mode: MechanicalDisplayMode::Hidden,
            }],
            &stack,
            &mut cache,
        )?;
        assert_eq!(hidden.geometry.len(), 1);
        assert_eq!(hidden.opaque_pick_count, 1);
        assert!(hidden.translucent.is_empty());

        let xray = build_with_shells(
            pcb_geom.clone(),
            &[AssemblyMechanicalSlice {
                mesh: &huge_shell,
                place: Place::IDENTITY,
                pick_id: 999,
                default_opacity: 0.35,
                mode: MechanicalDisplayMode::XRay,
            }],
            &stack,
            &mut cache,
        )?;
        assert_eq!(xray.opaque_pick_count, 1);
        assert_eq!(xray.geometry.len(), 2);
        assert_eq!(xray.translucent.len(), 1);
        assert!(!xray.stream.trans.is_empty());
        assert_eq!(
            xray.bounds, hidden.bounds,
            "toggling XRay enclosure must never expand PCB bounds or trigger camera re-fit"
        );

        let solid = build_with_shells(
            pcb_geom,
            &[AssemblyMechanicalSlice {
                mesh: &huge_shell,
                place: Place::IDENTITY,
                pick_id: 999,
                default_opacity: 0.35,
                mode: MechanicalDisplayMode::Solid,
            }],
            &stack,
            &mut cache,
        )?;
        assert_eq!(solid.opaque_pick_count, 2);
        assert_eq!(solid.geometry.len(), 2);
        assert!(solid.translucent.is_empty());
        assert_eq!(
            solid.bounds, hidden.bounds,
            "toggling Solid enclosure must never expand PCB bounds or trigger camera re-fit"
        );
        Ok(())
    }
}
