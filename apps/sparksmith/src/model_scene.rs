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
use solidcraft_viewport_gpu::view::{
    BlockBuilder, GpuScene, InstanceLook, InstancedMesh, LOD_PX, PaletteIndex, SceneBlock,
    SharedTris, TRI_SIZE, TriClass,
};
use sparksmith_solidcraft::{
    geom::{Aabb3, Vec3, prelude::*, srgb},
    look_graph::{self, LookKey, LoweredLook},
    material::BodyKind,
    scene::{Geometry, Place},
    stack::{Slot, Stack},
    viewport::surface::{OpaqueSurface, unit_direction},
};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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

pub struct ModelScene {
    pub geometry: Vec<sparksmith_solidcraft::scene::Geometry>,
    /// Every body's opaque vertices (`tris`, grouped by view layer in
    /// [`ViewLayer`] order), its palette and its material stream (`graphs`).
    /// The viewport takes it.
    pub stream: GpuScene,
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
}

/// One definition mesh drawn at each of its placements: its shared
/// triangles (and coarser levels) and every placement of it in one view
/// layer and material.
pub struct Instanced {
    pub layer: ViewLayer,
    /// The look's plain colour.
    pub colour: [u8; 4],
    /// A placement each, in `bodies` order.
    pub mesh: InstancedMesh,
    /// The material its placements are shaded with, unless the stream draws
    /// them ([`stream_shaded`]).
    pub look: Option<Arc<LoweredLook>>,
    /// The index in [`ModelScene::geometry`] of each placement.
    pub bodies: Vec<usize>,
}

/// Fewest triangles a definition mesh is simplified from for coarser
/// levels, and fewest a level keeps.
const LOD_FROM: usize = 96;
const LOD_MIN: usize = 16;

impl Instanced {
    /// `mesh`, placements of this group, shaded through its look in `scene`.
    pub fn shaded(&self, scene: &mut GpuScene, mut mesh: InstancedMesh) -> InstancedMesh {
        mesh.graph = self.look.as_ref().and_then(|look| {
            scene
                .graphs
                .material(&look.ir, &look.words, &look.base)
                .ok()
        });
        mesh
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
            graph: None,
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
        let kept = (kept.count() > 0).then(|| self.shaded(scene, kept));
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
            graph: None,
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

/// Whether the material stream shades a body drawn instanced: a body a film
/// lies on ([`Stack::buried`]), whose covered faces the stream leaves out.
/// Other instanced bodies are shaded from their shared triangles, after
/// the stream.
fn stream_shaded(g: &Geometry, stack: &Stack) -> bool {
    stack.buried(g.kind, g.layer)
}

/// The placed and the large bodies of `geometry` grouped by definition
/// mesh, material and view layer, with coarser levels of each mesh placed
/// more than once.
/// [`instance`] for bodies drawn beside a model (Component 3D decals).
pub fn instance_bodies(geometry: &[Geometry]) -> Result<Vec<Instanced>, String> {
    instance(geometry, &Stack::none().map_err(|e| e.to_string())?)
}

/// Grouped as [`instance_bodies`] says, in the stack's draw order
/// ([`Slot::rank`]; model order within a rank).
fn instance(geometry: &[Geometry], stack: &Stack) -> Result<Vec<Instanced>, String> {
    let mut out: Vec<Instanced> = Vec::new();
    let mut palette = palette_of(geometry);
    let mut by: HashMap<(usize, LookKey, ViewLayer), usize> = HashMap::new();
    let mut looks = Looks::default();
    static NEXT_MESH_KEY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let mut tris: HashMap<usize, (u64, Arc<SharedTris>, Levels)> = HashMap::new();
    let uses = {
        let mut uses: HashMap<usize, usize> = HashMap::new();
        for g in geometry.iter().filter(|g| g.place.is_some()) {
            *uses.entry(Arc::as_ptr(&g.mesh) as usize).or_default() += 1;
        }
        uses
    };
    let mut bytes = 0usize;
    for (index, g) in geometry.iter().enumerate() {
        if streamed(g) {
            continue;
        }
        let place = g.place.unwrap_or(Place::IDENTITY);
        let layer = ViewLayer::of_body(g);
        let address = Arc::as_ptr(&g.mesh) as usize;
        let colour = plain_colour(g.surface);
        let look_key = look_graph::look_key(g.surface, g.detail);
        let look = if stream_shaded(g, stack) {
            None
        } else {
            Some(looks.get(g)?)
        };
        let at = *by.entry((address, look_key, layer)).or_insert_with(|| {
            let (mesh_key, shared, levels) = tris
                .entry(address)
                .or_insert_with(|| {
                    let mesh_key = NEXT_MESH_KEY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let several = uses.get(&address).is_some_and(|n| *n > 1);
                    // A film drawn on another body, unplaced, leaves out its
                    // faces that lie on that body (a legend's underside in the
                    // mask): drawn, they shade over the film's own top.
                    let film = g.place.is_none() && g.kind.slot(g.layer).overlays();
                    let view = LayerView::default();
                    let shared =
                        Arc::new(indexed(&g.mesh, |n| !(film && covered(g, n, stack, &view))));
                    (
                        mesh_key,
                        shared,
                        if several { levels(&g.mesh) } else { Vec::new() },
                    )
                })
                .clone();
            bytes = bytes.saturating_add(
                std::iter::once(&shared)
                    .chain(levels.iter().map(|(t, _)| t))
                    .map(|t| gpu_bytes(t))
                    .sum(),
            );
            out.push(Instanced {
                layer,
                colour,
                mesh: InstancedMesh {
                    key: mesh_key,
                    tris: shared,
                    instances: Vec::new(),
                    look: InstanceLook::Opaque,
                    levels,
                    closed: false,
                    graph: None,
                    edges: None,
                },
                look,
                bodies: Vec::new(),
            });
            out.len() - 1
        });
        if let Some(group) = out.get_mut(at) {
            group.mesh.place(place.rows_f32(), palette.color(colour));
            group.bodies.push(index);
            bytes = bytes.saturating_add(solidcraft_viewport_gpu::view::INSTANCE_SIZE);
        }
        if bytes > MAX_INSTANCED_BYTES {
            return Err("model too large for the 3D view".into());
        }
    }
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

/// The bodies of `geometry` in buffer order: grouped by view layer, in
/// model order within a layer. Placed and large bodies are drawn instanced
/// instead ([`streamed`]).
fn ordered(geometry: &[Geometry]) -> Vec<(ViewLayer, &Geometry)> {
    let mut out: Vec<(ViewLayer, &Geometry)> = geometry
        .iter()
        .filter(|g| streamed(g))
        .map(|g| (ViewLayer::of_body(g), g))
        .collect();
    // A stable sort keeps model order inside each layer.
    out.sort_by_key(|(layer, _)| *layer);
    out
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
pub fn pack(
    geometry: &[Geometry],
    decals: &[Geometry],
    view: &LayerView,
    stack: &Stack,
) -> Result<(GpuScene, Runs), String> {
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

    /// The faded colour of a body of plain colour `rgba`.
    pub fn faded(&self, rgba: [u8; 4]) -> [u8; 4] {
        [rgba[0], rgba[1], rgba[2], self.alpha]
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
) -> Result<(GpuScene, Runs), String> {
    let bodies: Vec<(ViewLayer, &Geometry)> = ordered(geometry)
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
    scene
        .tris
        .try_reserve_exact(total)
        .map_err(|e| e.to_string())?;
    let mut looks = Looks::default();
    let mut runs: Runs = Vec::new();
    for (layer, g) in bodies {
        if let Some(fade) = fade.filter(|f| !f.keeps(g)) {
            let colour = scene.color(fade.faded(plain_colour(g.surface)));
            faded_tris(&mut scene, g, colour)?;
            continue;
        }
        let start = scene.tris.len();
        let colour = scene.color(plain_colour(g.surface));
        let look = looks.get(g)?;
        let material = scene
            .graphs
            .material(&look.ir, &look.words, &look.base)
            .map_err(|e| e.to_string())?;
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
                    scene.graphs.vertex(material, p, n, p);
                }
            }
        }
        let end = scene.tris.len();
        match runs.last_mut() {
            Some((last, run)) if *last == layer => run.end = end,
            _ => runs.push((layer, start..end)),
        }
    }
    pack_placed(&mut scene, &mut looks, geometry, decals, view, stack, fade)?;
    Ok((scene, runs))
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

/// Bytes the material stream may hold before a placed body's vertices go in.
fn stream_bytes(scene: &GpuScene) -> usize {
    scene.graphs.draws().iter().map(|d| d.vertices.len()).sum()
}

/// The instanced bodies the stream shades ([`stream_shaded`]) that `view`
/// shows, fewest placements of a definition first; past [`MAX_GRAPH_BYTES`]
/// the rest keep their plain colour.
fn pack_placed(
    scene: &mut GpuScene,
    looks: &mut Looks,
    geometry: &[Geometry],
    decals: &[Geometry],
    view: &LayerView,
    stack: &Stack,
    fade: Option<&Fade>,
) -> Result<(), String> {
    let mut uses: HashMap<usize, usize> = HashMap::new();
    // A faded body is drawn see-through, which no material shades.
    let placed: Vec<&Geometry> = geometry
        .iter()
        .chain(decals)
        .filter(|g| {
            !streamed(g)
                && stream_shaded(g, stack)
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
    for g in order {
        if stream_bytes(scene) > MAX_GRAPH_BYTES {
            break;
        }
        let look = looks.get(g)?;
        let material = scene
            .graphs
            .material(&look.ir, &look.words, &look.base)
            .map_err(|e| e.to_string())?;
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
                scene.graphs.vertex(material, at, n, at);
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
    let (stream, runs) = pack(&geometry, &[], &LayerView::default(), stack)?;
    let mut bounds = Aabb3::EMPTY;
    let mut flat: Vec<(u64, ViewLayer, BlockBuilder)> = Vec::new();
    let mut index: HashMap<(u64, ViewLayer), usize> = HashMap::new();
    for g in &geometry {
        bounds.add(Vec3::new(g.min[0], g.min[1], g.min[2]));
        bounds.add(Vec3::new(g.max[0], g.max[1], g.max[2]));
        // A placed body highlights from its instanced mesh.
        let Some(item) = g.item.filter(|_| g.place.is_none()) else {
            continue;
        };
        let segment = ViewLayer::of_body(g);
        let at = *index.entry((item, segment)).or_insert_with(|| {
            flat.push((item, segment, BlockBuilder::default()));
            flat.len() - 1
        });
        let Some((_, _, builder)) = flat.get_mut(at) else {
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
    let shadows = shadows(&geometry, &bounds, stack);
    let instanced = instance(&geometry, stack)?;
    Ok(ModelScene {
        instanced,
        geometry,
        stream,
        runs,
        shadows,
        highlight: flat
            .into_iter()
            .map(|(item, segment, builder)| {
                (
                    item,
                    segment,
                    SceneBlock {
                        key: next_key(),
                        bytes: builder.freeze(),
                    },
                )
            })
            .collect(),
        bounds,
        stack: stack.clone(),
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
            start: [5.0, 5.0],
            end: [25.0, 5.0],
            width: 0.3,
            layer: sparksmith_core::CopperLayer::Top,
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
        let [width, depth] = project.board_size;
        project.board_size = [
            width.max(columns as f64 * 1.27 + 6.0),
            depth + rows as f64 * 1.27 + 4.0,
        ];
        for k in 0..count {
            let id = project.allocate()?;
            project.vias.push(sparksmith_core::Via {
                id,
                net,
                position: [
                    3.0 + (k % columns) as f64 * 1.27,
                    depth + 2.0 + (k / columns) as f64 * 1.27,
                ],
                drill: 0.3,
                diameter: 0.6,
                span: sparksmith_core::ViaSpan::Through,
                tented: k % 2 == 0,
                fill: Default::default(),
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
            let group_ptr = group
                .bodies
                .first()
                .map(|at| Arc::as_ptr(&scene.geometry[*at].mesh) as usize);
            for (k, at) in group.bodies.iter().enumerate() {
                let g = &scene.geometry[*at];
                assert_eq!(Some(Arc::as_ptr(&g.mesh) as usize), group_ptr);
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
            let (packed, runs) = pack(&scene.geometry, &[], &view, &scene.stack)?;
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
                    stream_bytes(&packed),
                    stream_bytes(&scene.stream),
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
        let graphs = &scene.stream.graphs;
        let mut seen = std::collections::HashSet::new();
        // Where each draw's stream has been read to.
        let mut read: HashMap<usize, usize> = HashMap::new();
        for (_, g) in ordered(&scene.geometry)
            .into_iter()
            .filter(|(_, g)| streamed(g))
        {
            let look = look_graph::lower_look(g.surface, g.detail)?;
            let (at, draw) = graphs
                .draws()
                .iter()
                .enumerate()
                .find(|(i, d)| {
                    d.shape == look.ir.shape && d.vertices.len() > read.get(i).copied().unwrap_or(0)
                })
                .ok_or("no draw of the body's shape")?;
            assert_eq!(draw.object, look.ir.object_space, "{:?}", g.kind);
            let stride = if draw.object { 40 } else { 28 };
            let start = read.entry(at).or_default();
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
            let body = draw
                .vertices
                .get(*start..*start + bytes)
                .ok_or("short stream")?;
            *start += bytes;
            let Some(vertex) = body.chunks_exact(stride).next() else {
                continue;
            };
            let record = u32::from_le_bytes(vertex[24..28].try_into()?) as usize;
            let page = graphs.pages().get(draw.page as usize).ok_or("no page")?;
            let word = |i: usize| f32::from_bits(page.words[record * 4 + i]);
            // The base response, then the graph's own uniforms.
            let base = g.surface.base_color();
            assert!((f64::from(word(0)) - base.x).abs() < 1e-3, "{:?}", g.kind);
            assert_eq!(word(3), g.surface.metallic() as f32, "{:?}", g.kind);
            assert_eq!(word(4), g.surface.roughness() as f32, "{:?}", g.kind);
            match g.surface.clear_coat() {
                Some(coat) => {
                    assert_eq!(word(6), 1.0, "{:?}", g.kind);
                    assert_eq!(word(7), coat.roughness() as f32, "{:?}", g.kind);
                    assert!((word(8) - 1.52).abs() < 1e-3, "{:?}", g.kind);
                    assert_eq!(word(5), 1.0, "the body under the coat has IOR 1");
                }
                None => assert_eq!(word(6), 0.0, "{:?}", g.kind),
            }
            for (i, w) in look.words.iter().enumerate() {
                assert_eq!(
                    page.words[record * 4 + 4 * BASE_VEC4 + i],
                    *w,
                    "{:?}: the graph's uniform {i}",
                    g.kind
                );
            }
            seen.insert((g.kind, g.detail.pattern));
        }
        use sparksmith_solidcraft::material::Pattern;
        assert!(seen.contains(&(BodyKind::Substrate, Pattern::Weave)));
        assert!(seen.contains(&(BodyKind::MaskTop, Pattern::MaskPeelOverWeave)));
        assert!(seen.contains(&(BodyKind::MaskCap, Pattern::MaskPeel)));
        assert!(seen.contains(&(BodyKind::PadFinish, Pattern::None)));
        Ok(())
    }

    /// The vec4s of the base response at the head of a material record.
    const BASE_VEC4: usize = 7;

    /// Placed bodies join the material stream, one copy a placement, so their
    /// metal reflects the studio like the rest of the board.
    #[test]
    fn every_body_is_shaded_by_the_stream_or_from_its_shared_triangles()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let scene = demo_scene()?;
        let vertices: usize = scene
            .stream
            .graphs
            .draws()
            .iter()
            .map(|d| d.vertices.len() / if d.object { 40 } else { 28 })
            .sum();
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
            let (marked, _) = pack(&scene.geometry, &[], &view, &scene.stack)?;
            let (unmarked, _) = pack(&plain.geometry, &[], &view, &plain.stack)?;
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
            let (_, runs) = pack(&scene.geometry, &[], &view, stack)?;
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
                let mid = [
                    (track.start[0] + track.end[0]) / 2.0,
                    (track.start[1] + track.end[1]) / 2.0,
                ];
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
    fn instanced_mesh_keys_are_monotonic_across_rebuilds() -> Result<(), Box<dyn std::error::Error>>
    {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let model = sparksmith_solidcraft::project::build(&demo_project()?)?;
        let first = instance_bodies(&model.geometry)?;
        let second = instance_bodies(&model.geometry)?;
        assert!(!first.is_empty());
        let first_keys: std::collections::BTreeSet<u64> =
            first.iter().map(|i| i.mesh.key).collect();
        let second_keys: std::collections::BTreeSet<u64> =
            second.iter().map(|i| i.mesh.key).collect();
        assert!(
            first_keys.is_disjoint(&second_keys),
            "rebuilt InstancedMesh keys must be strictly monotonic, not raw Arc addresses"
        );
        Ok(())
    }
}
