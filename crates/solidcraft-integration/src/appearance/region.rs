//! Thin display slabs over planar regions with holes: the soldermask with
//! its openings and the finish over a land with its bore. A region is
//! inside any `fills` loop and outside every `cuts` loop (nonzero winding,
//! so overlapping openings merge). Its faces are triangulated per tile by
//! horizontal slabs: each tile clips the loops to its square, splits at
//! every vertex and crossing height and pairs the edges in each slab into
//! trapezoids. Walls stand wherever the region's inside meets its outside.
use crate::geom::prelude::*;
use crate::geom::{Mesh, Vec3};
use sparksmith_core::Point;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Side length of the deterministic world-anchored spatial tile grid (mm).
pub const SPATIAL_TILE_MM: f64 = 12.0;
/// Minimum cuts on a slab before emitting separate closed per-tile bodies
/// instead of a single merged body.
pub const TILED_BODY_MIN_CUTS: usize = 256;

/// A deterministic 2D cell coordinate on the world-anchored spatial tile grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TileKey(pub i32, pub i32);

impl TileKey {
    /// The tile containing `point` on a grid of `tile_mm` squares anchored at the origin.
    pub fn of(point: Point, tile_mm: f64) -> Self {
        Self(tile_coord(point[0], tile_mm), tile_coord(point[1], tile_mm))
    }

    /// World-space `[x0, y0, x1, y1]` bounds of this tile.
    pub fn window(self, tile_mm: f64) -> [f64; 4] {
        let x0 = f64::from(self.0) * tile_mm;
        let y0 = f64::from(self.1) * tile_mm;
        [x0, y0, x0 + tile_mm, y0 + tile_mm]
    }
}

fn tile_coord(v: f64, tile_mm: f64) -> i32 {
    let step = tile_mm.max(EPS);
    let c = (v / step).floor();
    if !c.is_finite() {
        return 0;
    }
    c.clamp(f64::from(i32::MIN / 2), f64::from(i32::MAX / 2)) as i32
}

/// Fast deterministic binary content hasher over quantized coordinates and specs
/// (replaces `format!("{:?}")` string hashing).
#[derive(Clone, Default)]
pub struct ContentHash(std::collections::hash_map::DefaultHasher);

impl ContentHash {
    pub fn new() -> Self {
        Self(std::collections::hash_map::DefaultHasher::new())
    }

    pub fn write_u8(&mut self, v: u8) {
        v.hash(&mut self.0);
    }

    pub fn write_bool(&mut self, v: bool) {
        self.write_u8(u8::from(v));
    }

    pub fn write_u32(&mut self, v: u32) {
        v.hash(&mut self.0);
    }

    pub fn write_i32(&mut self, v: i32) {
        v.hash(&mut self.0);
    }

    pub fn write_u64(&mut self, v: u64) {
        v.hash(&mut self.0);
    }

    pub fn write_i64(&mut self, v: i64) {
        v.hash(&mut self.0);
    }

    pub fn write_usize(&mut self, v: usize) {
        (v as u64).hash(&mut self.0);
    }

    /// Hash an `f64` canonically (normalizing `-0.0` to `+0.0`).
    pub fn write_f64(&mut self, v: f64) {
        let canonical = if v == 0.0 { 0.0_f64 } else { v };
        self.write_u64(canonical.to_bits());
    }

    /// Hash a millimetre value quantized to whole nanometres (1e-6 mm).
    pub fn write_nm(&mut self, mm: f64) {
        let q = (mm * 1e6).round();
        let v = if q.is_finite() { q as i64 } else { 0 };
        self.write_i64(v);
    }

    pub fn write_point_nm(&mut self, p: Point) {
        self.write_nm(p[0]);
        self.write_nm(p[1]);
    }

    pub fn write_point_exact(&mut self, p: Point) {
        self.write_f64(p[0]);
        self.write_f64(p[1]);
    }

    pub fn write_loop_nm(&mut self, points: &[Point]) {
        self.write_usize(points.len());
        for p in points {
            self.write_point_nm(*p);
        }
    }

    pub fn write_str(&mut self, s: &str) {
        self.write_usize(s.len());
        self.0.write(s.as_bytes());
    }

    pub fn finish(&self) -> u64 {
        self.0.finish()
    }
}

/// Cached output of meshing one spatial tile (`None` when the clipped tile is empty).
#[derive(Clone)]
struct CachedTile {
    mesh: Arc<Mesh>,
    volume: f64,
    min: [f64; 3],
    max: [f64; 3],
}

/// Persistent memo of per-tile meshes keyed by deterministic binary content hash.
#[derive(Clone, Default)]
pub struct TileCache {
    entries: HashMap<u64, Option<CachedTile>>,
}

impl TileCache {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Carry an existing tile entry from `from` into `self` when a higher-level
    /// slab cache hit bypassed per-tile lookup.
    pub fn carry_from(&mut self, from: &Self, hash: u64) {
        if !self.entries.contains_key(&hash)
            && let Some(entry) = from.entries.get(&hash)
        {
            self.entries.insert(hash, entry.clone());
        }
    }
}

/// One non-empty closed tile mesh produced by [`tiled_slab_parts`].
#[derive(Clone)]
pub struct TilePiece {
    pub tile: TileKey,
    pub hash: u64,
    pub mesh: Arc<Mesh>,
    pub volume: f64,
    pub min: [f64; 3],
    pub max: [f64; 3],
}

/// Statistics for one tiled slab meshing pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileStats {
    /// Total occupied tiles considered.
    pub total: usize,
    /// Tiles meshed anew on this call.
    pub meshed: usize,
    /// Tiles reused from [`TileCache`].
    pub reused: usize,
}

/// Most tiles of one region; larger regions get larger tiles.
const MAX_TILES: usize = 16_384;
/// Edges of one tile beyond which crossings are not searched (overlapping
/// openings that dense are not expected on a board).
const MAX_CROSSING_EDGES: usize = 1024;
const EPS: f64 = 1e-9;
/// How far past its tile a wall piece is classified (well above the probe
/// distance, well below any tile).
const WALL_MARGIN_MM: f64 = 1e-4;
/// Wall pieces are not cut this close to their ends (a tenth of the
/// margin they are classified in).
const SLIVER_MM: f64 = WALL_MARGIN_MM / 10.0;
/// Edges whose directions differ by less than this sine are parallel.
const PARALLEL: f64 = 1e-9;
/// An edge ending this close to a wall piece still splits it: fill
/// outlines come rounded to about 1e-8 mm, so a fill edge meant to end on
/// a land's side can stop just short of it. Split there, the piece's part
/// along the fill's own edge matches that edge's piece and stands once.
const TOUCH_MM: f64 = 1e-7;

#[derive(Debug)]
pub struct Region {
    pub fills: Vec<Vec<Point>>,
    pub cuts: Vec<Vec<Point>>,
}

impl Region {
    /// The region moved by `by`.
    pub fn shifted(&self, by: Point) -> Region {
        let shift = |loops: &[Vec<Point>]| -> Vec<Vec<Point>> {
            loops
                .iter()
                .map(|l| l.iter().map(|p| [p[0] + by[0], p[1] + by[1]]).collect())
                .collect()
        };
        Region {
            fills: shift(&self.fills),
            cuts: shift(&self.cuts),
        }
    }

    /// Names the region's shape to a nanometre: equal keys, equal slabs.
    pub fn key(&self) -> Vec<u64> {
        let mut out = vec![self.fills.len() as u64, self.cuts.len() as u64];
        for l in self.fills.iter().chain(&self.cuts) {
            out.push(l.len() as u64);
            for p in l {
                // Two's-complement bits of the nanometre count.
                out.extend(p.map(|x| (x * 1e6).round() as i64 as u64));
            }
        }
        out
    }
}

#[derive(Clone, Copy)]
struct Edge {
    lo: Point,
    hi: Point,
    /// +1 for an edge drawn upward, -1 downward.
    dir: i32,
    fill: bool,
}

impl Edge {
    fn x_at(&self, y: f64) -> f64 {
        let dy = self.hi[1] - self.lo[1];
        if dy.abs() < EPS {
            return self.lo[0];
        }
        self.lo[0] + (y - self.lo[1]) / dy * (self.hi[0] - self.lo[0])
    }
}

/// A slab mesh of `region` from `z0` up to `z1`, with square tiles of at
/// least `tile` mm.
pub fn slab(region: &Region, z0: f64, z1: f64, tile: f64) -> Mesh {
    let mut mesh = Mesh::default();
    let fills: Vec<Vec<Point>> = region.fills.iter().filter_map(|l| clean(l)).collect();
    let cuts: Vec<Vec<Point>> = region.cuts.iter().filter_map(|l| clean(l)).collect();
    if fills.is_empty() || z1 - z0 <= EPS {
        return mesh;
    }
    let (mut lo, mut hi) = ([f64::MAX; 2], [f64::MIN; 2]);
    for p in fills.iter().flatten() {
        for k in 0..2 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    let size = [hi[0] - lo[0], hi[1] - lo[1]];
    if !(size[0] > EPS && size[1] > EPS && size[0].is_finite() && size[1].is_finite()) {
        return mesh;
    }
    let mut step = tile.max(EPS);
    let tiles = |step: f64| {
        let n = |s: f64| ((s / step).ceil() as usize).max(1);
        (n(size[0]), n(size[1]))
    };
    while {
        let (nx, ny) = tiles(step);
        nx.saturating_mul(ny) > MAX_TILES
    } {
        step *= 2.0;
    }
    let (nx, ny) = tiles(step);
    let tile_of = |v: f64, k: usize, n: usize| -> usize {
        (((v - lo[k]) / step).floor().max(0.0) as usize).min(n - 1)
    };
    // Loops per tile, by their boxes.
    let loops: Vec<(&Vec<Point>, bool)> = fills
        .iter()
        .map(|l| (l, true))
        .chain(cuts.iter().map(|l| (l, false)))
        .collect();
    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); nx * ny];
    for (index, (points, _)) in loops.iter().enumerate() {
        let (mut a, mut b) = ([f64::MAX; 2], [f64::MIN; 2]);
        for p in points.iter() {
            for k in 0..2 {
                a[k] = a[k].min(p[k]);
                b[k] = b[k].max(p[k]);
            }
        }
        if b[0] < lo[0] || b[1] < lo[1] || a[0] > hi[0] || a[1] > hi[1] {
            continue;
        }
        // A loop reaching within the wall margin of a tile is that tile's
        // too: its walls are classified, and split, that far past the tile.
        let m = WALL_MARGIN_MM;
        for ty in tile_of(a[1] - m, 1, ny)..=tile_of(b[1] + m, 1, ny) {
            for tx in tile_of(a[0] - m, 0, nx)..=tile_of(b[0] + m, 0, nx) {
                buckets[ty * nx + tx].push(index);
            }
        }
    }
    let mut walls: Vec<Vec<(Point, Point)>> = vec![Vec::new(); nx * ny];
    for (points, _) in &loops {
        let n = points.len();
        for i in 0..n {
            let (a, b) = (points[i], points[(i + 1) % n]);
            // Pieces cut at the tile lines, so each lies in the tile it is
            // classified in. A line crossing within [`SLIVER_MM`] of an end
            // cuts nothing: the piece reaches that little past its tile,
            // well inside the margin it is classified in, and a sliver that
            // short would be classified at its corner, where the probes
            // either side of it can both fall outside the region.
            let length = (b[0] - a[0]).hypot(b[1] - a[1]);
            let sliver = if length > 0.0 {
                SLIVER_MM / length
            } else {
                0.0
            };
            let mut ts = vec![0.0, 1.0];
            for k in 0..2 {
                let d = b[k] - a[k];
                if d.abs() < EPS {
                    continue;
                }
                let (from, to) = (a[k].min(b[k]), a[k].max(b[k]));
                let first = ((from - lo[k]) / step).ceil() as i64;
                let last = ((to - lo[k]) / step).floor() as i64;
                for line in first.max(0)..=last.min(first.max(0) + 4096) {
                    let t = (lo[k] + line as f64 * step - a[k]) / d;
                    if t > sliver && t < 1.0 - sliver {
                        ts.push(t);
                    }
                }
                // And at the far side of the fills' box (no tile line
                // need lie there): a cut's edge running out of the box is
                // kept up to it, not dropped whole by its midpoint.
                let t = (hi[k] - a[k]) / d;
                if t > 0.0 && t < 1.0 {
                    ts.push(t);
                }
            }
            ts.sort_by(f64::total_cmp);
            ts.dedup_by(|x, y| (*x - *y).abs() < EPS);
            for w in ts.windows(2) {
                let (t0, t1) = (w[0], w[1]);
                let p = [a[0] + (b[0] - a[0]) * t0, a[1] + (b[1] - a[1]) * t0];
                let q = [a[0] + (b[0] - a[0]) * t1, a[1] + (b[1] - a[1]) * t1];
                let m = [(p[0] + q[0]) / 2.0, (p[1] + q[1]) / 2.0];
                if m[0] < lo[0] || m[1] < lo[1] || m[0] > hi[0] || m[1] > hi[1] {
                    continue;
                }
                walls[tile_of(m[1], 1, ny) * nx + tile_of(m[0], 0, nx)].push((p, q));
            }
        }
    }
    // Loops sharing an edge the same way round (two round ends on one
    // centre) stand one wall there, not two, even where rounding puts the
    // two copies in neighbouring tiles.
    let mut stood: std::collections::HashSet<[i64; 4]> = Default::default();
    let key = |p: Point, q: Point| {
        let k = |v: f64| (v * 1e7).round() as i64;
        [k(p[0]), k(p[1]), k(q[0]), k(q[1])]
    };
    for ty in 0..ny {
        for tx in 0..nx {
            let index = ty * nx + tx;
            let x0 = lo[0] + tx as f64 * step;
            let y0 = lo[1] + ty as f64 * step;
            let window = [x0, y0, (x0 + step).min(hi[0]), (y0 + step).min(hi[1])];
            let clipped: Vec<(Vec<Point>, bool)> = buckets[index]
                .iter()
                .filter_map(|&i| {
                    let (points, fill) = loops[i];
                    let c = clip(points, window);
                    (c.len() >= 3).then_some((c, fill))
                })
                .collect();
            faces(&mut mesh, &edges_of(&clipped), window, z0, z1);
            if walls[index].is_empty() {
                continue;
            }
            // Walls are classified a little past the tile, so a piece on its
            // border is judged on both sides.
            let m = WALL_MARGIN_MM;
            let grown = [window[0] - m, window[1] - m, window[2] + m, window[3] + m];
            let around: Vec<(Vec<Point>, bool)> = buckets[index]
                .iter()
                .filter_map(|&i| {
                    let (points, fill) = loops[i];
                    let c = clip(points, grown);
                    (c.len() >= 3).then_some((c, fill))
                })
                .collect();
            let edges = edges_of(&around);
            for &(p, q) in &walls[index] {
                // A piece another loop crosses is inside on one part and
                // outside on the other: classify each part on its own.
                for (a, b) in split(p, q, &around) {
                    if stood.insert(key(a, b)) {
                        wall(&mut mesh, &edges, a, b, z0, z1);
                    }
                }
            }
        }
    }
    mesh
}

fn hash_loop_nm(points: &[Point]) -> u64 {
    let mut h = ContentHash::new();
    h.write_loop_nm(points);
    h.finish()
}

fn loop_bounds(points: &[Point]) -> Option<[f64; 4]> {
    let first = *points.first()?;
    let mut b = [first[0], first[1], first[0], first[1]];
    for p in points.iter().skip(1) {
        b[0] = b[0].min(p[0]);
        b[1] = b[1].min(p[1]);
        b[2] = b[2].max(p[0]);
        b[3] = b[3].max(p[1]);
    }
    Some(b)
}

fn wall_dedup_key(p: Point, q: Point) -> [i64; 4] {
    let k = |v: f64| (v * 1e7).round() as i64;
    [k(p[0]), k(p[1]), k(q[0]), k(q[1])]
}

/// Partition `region` onto a deterministic `tile_mm` world-anchored spatial
/// grid (`TileKey(i32, i32)`), mesh cache-miss tiles in parallel across cores,
/// and return one watertight closed [`TilePiece`] per non-empty tile.
///
/// Unchanged tiles are taken from `cache` and preserved in `next`.
pub fn tiled_slab_parts(
    region: &Region,
    z0: f64,
    z1: f64,
    tile_mm: f64,
    sub_tile_mm: f64,
    cache: &TileCache,
    next: &mut TileCache,
) -> (Vec<TilePiece>, TileStats) {
    let fills: Vec<Vec<Point>> = region.fills.iter().filter_map(|l| clean(l)).collect();
    let cuts: Vec<Vec<Point>> = region.cuts.iter().filter_map(|l| clean(l)).collect();
    if fills.is_empty() || z1 - z0 <= EPS {
        return (Vec::new(), TileStats::default());
    }
    let step = tile_mm.max(EPS);
    let fill_hashes: Vec<u64> = fills.iter().map(|l| hash_loop_nm(l)).collect();
    let cut_hashes: Vec<u64> = cuts.iter().map(|l| hash_loop_nm(l)).collect();

    let mut tile_fills: BTreeMap<TileKey, Vec<usize>> = BTreeMap::new();
    for (fi, points) in fills.iter().enumerate() {
        let Some(b) = loop_bounds(points) else {
            continue;
        };
        let tx0 = tile_coord(b[0], step);
        let ty0 = tile_coord(b[1], step);
        let tx1 = tile_coord(b[2] - EPS, step).max(tx0);
        let ty1 = tile_coord(b[3] - EPS, step).max(ty0);
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                tile_fills.entry(TileKey(tx, ty)).or_default().push(fi);
            }
        }
    }
    if tile_fills.is_empty() {
        return (Vec::new(), TileStats::default());
    }

    let mut tile_cuts: HashMap<TileKey, Vec<usize>> = HashMap::new();
    for (ci, points) in cuts.iter().enumerate() {
        let Some(b) = loop_bounds(points) else {
            continue;
        };
        let tx0 = tile_coord(b[0], step);
        let ty0 = tile_coord(b[1], step);
        let tx1 = tile_coord(b[2] - EPS, step).max(tx0);
        let ty1 = tile_coord(b[3] - EPS, step).max(ty0);
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let key = TileKey(tx, ty);
                if tile_fills.contains_key(&key) {
                    tile_cuts.entry(key).or_default().push(ci);
                }
            }
        }
    }

    let mut jobs: Vec<(TileKey, u64, Vec<usize>, Vec<usize>)> =
        Vec::with_capacity(tile_fills.len());
    let mut missing: Vec<usize> = Vec::new();
    let mut stats = TileStats {
        total: tile_fills.len(),
        meshed: 0,
        reused: 0,
    };

    for (tile_key, f_idx) in tile_fills {
        let c_idx = tile_cuts.remove(&tile_key).unwrap_or_default();
        let mut h = ContentHash::new();
        h.write_u8(1); // close_seams = true
        h.write_i32(tile_key.0);
        h.write_i32(tile_key.1);
        h.write_f64(z0);
        h.write_f64(z1);
        h.write_f64(step);
        h.write_f64(sub_tile_mm);
        h.write_usize(f_idx.len());
        for &fi in &f_idx {
            h.write_u64(fill_hashes[fi]);
        }
        h.write_usize(c_idx.len());
        for &ci in &c_idx {
            h.write_u64(cut_hashes[ci]);
        }
        let hash = h.finish();
        if let Some(entry) = cache.entries.get(&hash).or_else(|| next.entries.get(&hash)) {
            next.entries.insert(hash, entry.clone());
            stats.reused += 1;
        } else {
            missing.push(jobs.len());
            stats.meshed += 1;
        }
        jobs.push((tile_key, hash, f_idx, c_idx));
    }

    let slots: Vec<std::sync::OnceLock<Option<CachedTile>>> =
        missing.iter().map(|_| std::sync::OnceLock::new()).collect();
    let missing_indices: Vec<usize> = (0..missing.len()).collect();
    crate::project::on_threads(&missing_indices, |&slot_i| {
        if let (Some(&job_i), Some(slot)) = (missing.get(slot_i), slots.get(slot_i))
            && let Some((tile_key, _, f_idx, c_idx)) = jobs.get(job_i)
        {
            let window = tile_key.window(step);
            let clipped_fills: Vec<Vec<Point>> = f_idx
                .iter()
                .filter_map(|&fi| {
                    let c = clip(&fills[fi], window);
                    (c.len() >= 3 && signed_area(&c).abs() > EPS * EPS).then_some(c)
                })
                .collect();
            let built = if clipped_fills.is_empty() {
                None
            } else {
                let clipped_cuts: Vec<Vec<Point>> = c_idx
                    .iter()
                    .filter_map(|&ci| {
                        let c = clip(&cuts[ci], window);
                        (c.len() >= 3 && signed_area(&c).abs() > EPS * EPS).then_some(c)
                    })
                    .collect();
                let mesh = slab(
                    &Region {
                        fills: clipped_fills,
                        cuts: clipped_cuts,
                    },
                    z0,
                    z1,
                    sub_tile_mm,
                );
                let volume = mesh.measure().volume;
                if mesh.triangles.is_empty() || !(volume > EPS && volume.is_finite()) {
                    None
                } else {
                    let b = mesh.bounds();
                    Some(CachedTile {
                        mesh: Arc::new(mesh),
                        volume,
                        min: [b.min.x, b.min.y, b.min.z],
                        max: [b.max.x, b.max.y, b.max.z],
                    })
                }
            };
            let _ = slot.set(built);
        }
    });

    for (job_i, slot) in missing.into_iter().zip(slots) {
        let hash = jobs[job_i].1;
        let built = slot.into_inner().flatten();
        next.entries.insert(hash, built);
    }

    let mut out = Vec::with_capacity(jobs.len());
    for (tile, hash, _, _) in jobs {
        if let Some(Some(cached)) = next.entries.get(&hash) {
            out.push(TilePiece {
                tile,
                hash,
                mesh: Arc::clone(&cached.mesh),
                volume: cached.volume,
                min: cached.min,
                max: cached.max,
            });
        }
    }
    (out, stats)
}

/// Partition `region` onto a deterministic `tile_mm` world-anchored spatial
/// grid (`TileKey(i32, i32)`), mesh cache-miss tiles in parallel across cores,
/// and stitch them seamlessly (with no internal seam walls) into a single
/// closed [`Mesh`].
pub fn tiled_slab_merged(
    region: &Region,
    z0: f64,
    z1: f64,
    tile_mm: f64,
    sub_tile_mm: f64,
    cache: &TileCache,
    next: &mut TileCache,
) -> (Mesh, TileStats) {
    let fills: Vec<Vec<Point>> = region.fills.iter().filter_map(|l| clean(l)).collect();
    let cuts: Vec<Vec<Point>> = region.cuts.iter().filter_map(|l| clean(l)).collect();
    if fills.is_empty() || z1 - z0 <= EPS {
        return (Mesh::default(), TileStats::default());
    }
    let (mut lo, mut hi) = ([f64::MAX; 2], [f64::MIN; 2]);
    for p in fills.iter().flatten() {
        for k in 0..2 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    let size = [hi[0] - lo[0], hi[1] - lo[1]];
    if !(size[0] > EPS && size[1] > EPS && size[0].is_finite() && size[1].is_finite()) {
        return (Mesh::default(), TileStats::default());
    }

    let step = tile_mm.max(EPS);
    let loops: Vec<(&Vec<Point>, bool)> = fills
        .iter()
        .map(|l| (l, true))
        .chain(cuts.iter().map(|l| (l, false)))
        .collect();
    let loop_hashes: Vec<u64> = loops.iter().map(|(l, _)| hash_loop_nm(l)).collect();

    let min_tx = tile_coord(lo[0] - WALL_MARGIN_MM, step);
    let max_tx = tile_coord(hi[0] + WALL_MARGIN_MM, step);
    let min_ty = tile_coord(lo[1] - WALL_MARGIN_MM, step);
    let max_ty = tile_coord(hi[1] + WALL_MARGIN_MM, step);

    let mut tile_buckets: BTreeMap<TileKey, Vec<usize>> = BTreeMap::new();
    let mut fill_tiles: HashSet<TileKey> = HashSet::new();
    for (index, (points, is_fill)) in loops.iter().enumerate() {
        let Some(b) = loop_bounds(points) else {
            continue;
        };
        if b[2] < lo[0] - WALL_MARGIN_MM
            || b[3] < lo[1] - WALL_MARGIN_MM
            || b[0] > hi[0] + WALL_MARGIN_MM
            || b[1] > hi[1] + WALL_MARGIN_MM
        {
            continue;
        }
        let tx0 = tile_coord(b[0] - WALL_MARGIN_MM, step).max(min_tx);
        let ty0 = tile_coord(b[1] - WALL_MARGIN_MM, step).max(min_ty);
        let tx1 = tile_coord(b[2] + WALL_MARGIN_MM, step).min(max_tx);
        let ty1 = tile_coord(b[3] + WALL_MARGIN_MM, step).min(max_ty);
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let key = TileKey(tx, ty);
                if *is_fill {
                    fill_tiles.insert(key);
                }
                tile_buckets.entry(key).or_default().push(index);
            }
        }
    }
    tile_buckets.retain(|k, _| fill_tiles.contains(k));
    if tile_buckets.is_empty() {
        return (Mesh::default(), TileStats::default());
    }

    let mut jobs: Vec<(TileKey, u64, Vec<usize>)> = Vec::with_capacity(tile_buckets.len());
    let mut missing: Vec<usize> = Vec::new();
    let mut stats = TileStats {
        total: tile_buckets.len(),
        meshed: 0,
        reused: 0,
    };
    for (tile_key, indices) in tile_buckets {
        let mut h = ContentHash::new();
        h.write_u8(0); // close_seams = false (seamless merged tile)
        h.write_i32(tile_key.0);
        h.write_i32(tile_key.1);
        h.write_f64(z0);
        h.write_f64(z1);
        h.write_f64(step);
        h.write_f64(sub_tile_mm);
        h.write_usize(indices.len());
        for &idx in &indices {
            h.write_bool(loops[idx].1);
            h.write_u64(loop_hashes[idx]);
        }
        let hash = h.finish();
        if let Some(entry) = cache.entries.get(&hash).or_else(|| next.entries.get(&hash)) {
            next.entries.insert(hash, entry.clone());
            stats.reused += 1;
        } else {
            missing.push(jobs.len());
            stats.meshed += 1;
        }
        jobs.push((tile_key, hash, indices));
    }

    let slots: Vec<std::sync::OnceLock<Option<CachedTile>>> =
        missing.iter().map(|_| std::sync::OnceLock::new()).collect();
    let missing_indices: Vec<usize> = (0..missing.len()).collect();
    crate::project::on_threads(&missing_indices, |&slot_i| {
        if let (Some(&job_i), Some(slot)) = (missing.get(slot_i), slots.get(slot_i))
            && let Some((tile_key, _, indices)) = jobs.get(job_i)
        {
            let mesh = mesh_open_tile(*tile_key, step, sub_tile_mm, z0, z1, &loops, indices);
            let built = if mesh.triangles.is_empty() {
                None
            } else {
                let b = mesh.bounds();
                Some(CachedTile {
                    mesh: Arc::new(mesh),
                    volume: 0.0,
                    min: [b.min.x, b.min.y, b.min.z],
                    max: [b.max.x, b.max.y, b.max.z],
                })
            };
            let _ = slot.set(built);
        }
    });

    for (job_i, slot) in missing.into_iter().zip(slots) {
        let hash = jobs[job_i].1;
        let built = slot.into_inner().flatten();
        next.entries.insert(hash, built);
    }

    let mut total_verts = 0usize;
    let mut total_tris = 0usize;
    let mut pieces: Vec<&Mesh> = Vec::with_capacity(jobs.len());
    for (_, hash, _) in &jobs {
        if let Some(Some(cached)) = next.entries.get(hash) {
            total_verts += cached.mesh.positions.len();
            total_tris += cached.mesh.triangles.len();
            pieces.push(&cached.mesh);
        }
    }
    let mut merged = Mesh::default();
    merged.positions.reserve(total_verts);
    merged.normals.reserve(total_verts);
    merged.triangles.reserve(total_tris);
    merged.tri_face.reserve(total_tris);
    for piece in pieces {
        let base = u32::try_from(merged.positions.len()).unwrap_or(u32::MAX);
        merged.positions.extend_from_slice(&piece.positions);
        merged.normals.extend_from_slice(&piece.normals);
        merged.triangles.extend(
            piece
                .triangles
                .iter()
                .map(|t| [t[0] + base, t[1] + base, t[2] + base]),
        );
        merged.tri_face.extend_from_slice(&piece.tri_face);
    }
    (merged, stats)
}

/// Mesh one 12 mm tile seamlessly (no internal walls along the tile borders),
/// subdividing internally at `sub_tile_mm` for fast scanline triangulation.
fn mesh_open_tile(
    tile_key: TileKey,
    tile_mm: f64,
    sub_tile_mm: f64,
    z0: f64,
    z1: f64,
    all_loops: &[(&Vec<Point>, bool)],
    indices: &[usize],
) -> Mesh {
    let mut mesh = Mesh::default();
    let window = tile_key.window(tile_mm);
    let sub_step = sub_tile_mm.max(EPS).min(tile_mm);
    let nx = ((tile_mm / sub_step).ceil() as usize).max(1);
    let ny = nx;
    let sub_of = |v: f64, origin: f64, n: usize| -> usize {
        (((v - origin) / sub_step).floor().max(0.0) as usize).min(n - 1)
    };

    // Sub-tile buckets for the loops touching this 12 mm tile.
    let mut sub_buckets: Vec<Vec<usize>> = vec![Vec::new(); nx * ny];
    for &idx in indices {
        let (points, _) = all_loops[idx];
        let Some(b) = loop_bounds(points) else {
            continue;
        };
        let m = WALL_MARGIN_MM;
        if b[2] < window[0] - m
            || b[3] < window[1] - m
            || b[0] > window[2] + m
            || b[1] > window[3] + m
        {
            continue;
        }
        let sx0 = sub_of(b[0] - m, window[0], nx);
        let sy0 = sub_of(b[1] - m, window[1], ny);
        let sx1 = sub_of(b[2] + m, window[0], nx);
        let sy1 = sub_of(b[3] + m, window[1], ny);
        for sy in sy0..=sy1 {
            for sx in sx0..=sx1 {
                sub_buckets[sy * nx + sx].push(idx);
            }
        }
    }

    // Cut original edges at world-anchored sub-tile lines and assign pieces
    // whose quantized midpoint belongs to this 12 mm tile.
    let mut sub_walls: Vec<Vec<(Point, Point)>> = vec![Vec::new(); nx * ny];
    for &idx in indices {
        let (points, _) = all_loops[idx];
        let n = points.len();
        for i in 0..n {
            let (a, b) = (points[i], points[(i + 1) % n]);
            let seg_lo_x = a[0].min(b[0]);
            let seg_hi_x = a[0].max(b[0]);
            let seg_lo_y = a[1].min(b[1]);
            let seg_hi_y = a[1].max(b[1]);
            if seg_hi_x < window[0] - WALL_MARGIN_MM
                || seg_lo_x > window[2] + WALL_MARGIN_MM
                || seg_hi_y < window[1] - WALL_MARGIN_MM
                || seg_lo_y > window[3] + WALL_MARGIN_MM
            {
                continue;
            }
            let length = (b[0] - a[0]).hypot(b[1] - a[1]);
            let sliver = if length > 0.0 {
                SLIVER_MM / length
            } else {
                0.0
            };
            let mut ts = vec![0.0, 1.0];
            for k in 0..2 {
                let d = b[k] - a[k];
                if d.abs() < EPS {
                    continue;
                }
                let (from, to) = (a[k].min(b[k]), a[k].max(b[k]));
                let origin = window[k];
                let end_c = origin + tile_mm;
                // Cut at this tile's own borders and its internal sub-tile lines.
                for line in [origin, end_c] {
                    if line > from && line < to {
                        let t = (line - a[k]) / d;
                        if t > sliver && t < 1.0 - sliver {
                            ts.push(t);
                        }
                    }
                }
                let lo_c = from.max(origin);
                let hi_c = to.min(end_c);
                if hi_c > lo_c {
                    let first_sub = ((lo_c - origin) / sub_step).ceil() as i64;
                    let last_sub = ((hi_c - origin) / sub_step).floor() as i64;
                    for line in first_sub.max(1)..=last_sub.min((nx as i64).saturating_sub(1)) {
                        let t = (origin + line as f64 * sub_step - a[k]) / d;
                        if t > sliver && t < 1.0 - sliver {
                            ts.push(t);
                        }
                    }
                }
            }
            ts.sort_by(f64::total_cmp);
            ts.dedup_by(|x, y| (*x - *y).abs() < EPS);
            for w in ts.windows(2) {
                let (t0, t1) = (w[0], w[1]);
                let p = [a[0] + (b[0] - a[0]) * t0, a[1] + (b[1] - a[1]) * t0];
                let q = [a[0] + (b[0] - a[0]) * t1, a[1] + (b[1] - a[1]) * t1];
                let m = [(p[0] + q[0]) / 2.0, (p[1] + q[1]) / 2.0];
                // Quantize midpoint before assigning to a 12 mm tile so
                // coincident edges always land in the exact same tile.
                let qm = [(m[0] * 1e7).round() / 1e7, (m[1] * 1e7).round() / 1e7];
                if TileKey::of(qm, tile_mm) != tile_key {
                    continue;
                }
                let sx = sub_of(m[0], window[0], nx);
                let sy = sub_of(m[1], window[1], ny);
                sub_walls[sy * nx + sx].push((p, q));
            }
        }
    }

    let mut stood: HashSet<[i64; 4]> = HashSet::new();
    for sy in 0..ny {
        for sx in 0..nx {
            let sub_i = sy * nx + sx;
            let sx0 = window[0] + sx as f64 * sub_step;
            let sy0 = window[1] + sy as f64 * sub_step;
            let sub_win = [
                sx0,
                sy0,
                (sx0 + sub_step).min(window[2]),
                (sy0 + sub_step).min(window[3]),
            ];
            let clipped: Vec<(Vec<Point>, bool)> = sub_buckets[sub_i]
                .iter()
                .filter_map(|&idx| {
                    let (points, fill) = all_loops[idx];
                    let c = clip(points, sub_win);
                    (c.len() >= 3).then_some((c, fill))
                })
                .collect();
            faces(&mut mesh, &edges_of(&clipped), sub_win, z0, z1);
            if sub_walls[sub_i].is_empty() {
                continue;
            }
            let m = WALL_MARGIN_MM;
            let grown = [
                sub_win[0] - m,
                sub_win[1] - m,
                sub_win[2] + m,
                sub_win[3] + m,
            ];
            let around: Vec<(Vec<Point>, bool)> = sub_buckets[sub_i]
                .iter()
                .filter_map(|&idx| {
                    let (points, fill) = all_loops[idx];
                    let c = clip(points, grown);
                    (c.len() >= 3).then_some((c, fill))
                })
                .collect();
            let edges = edges_of(&around);
            for &(p, q) in &sub_walls[sub_i] {
                for (a, b) in split(p, q, &around) {
                    if stood.insert(wall_dedup_key(a, b)) {
                        wall(&mut mesh, &edges, a, b, z0, z1);
                    }
                }
            }
        }
    }
    mesh
}

/// The piece `p`–`q` split where any edge of `loops` crosses it.
fn split(p: Point, q: Point, loops: &[(Vec<Point>, bool)]) -> Vec<(Point, Point)> {
    let r = [q[0] - p[0], q[1] - p[1]];
    let mut ts: Vec<f64> = Vec::new();
    let count: usize = loops.iter().map(|(l, _)| l.len()).sum();
    let edges = loops.iter().flat_map(|(l, _)| {
        let n = l.len();
        (0..n).map(move |i| (l[i], l[(i + 1) % n]))
    });
    let length = r[0].hypot(r[1]);
    if count <= MAX_CROSSING_EDGES {
        for (lo, hi) in edges {
            let s = [hi[0] - lo[0], hi[1] - lo[1]];
            let d = r[0] * s[1] - r[1] * s[0];
            // Parallel to the piece (to rounding: a clipped copy of the
            // piece's own edge), it does not cross it.
            if d.abs() < EPS * EPS || d.abs() <= PARALLEL * length * s[0].hypot(s[1]) {
                continue;
            }
            let w = [lo[0] - p[0], lo[1] - p[1]];
            let t = (w[0] * s[1] - w[1] * s[0]) / d;
            let u = (w[0] * r[1] - w[1] * r[0]) / d;
            let reach = TOUCH_MM / s[0].hypot(s[1]);
            if t > EPS && t < 1.0 - EPS && (-reach..=1.0 + reach).contains(&u) {
                ts.push(t);
            }
        }
    }
    if ts.is_empty() {
        return vec![(p, q)];
    }
    ts.push(0.0);
    ts.push(1.0);
    ts.sort_by(f64::total_cmp);
    ts.dedup_by(|a, b| (*a - *b).abs() < EPS);
    let at = |t: f64| [p[0] + r[0] * t, p[1] + r[1] * t];
    ts.windows(2).map(|w| (at(w[0]), at(w[1]))).collect()
}

/// Distinct points, counter-clockwise, at least a triangle.
fn clean(points: &[Point]) -> Option<Vec<Point>> {
    let mut out: Vec<Point> = points
        .iter()
        .copied()
        .filter(|p| p[0].is_finite() && p[1].is_finite())
        .collect();
    out.dedup_by(|a, b| (a[0] - b[0]).hypot(a[1] - b[1]) < EPS);
    while out.len() > 1
        && let (Some(first), Some(last)) = (out.first(), out.last())
        && (first[0] - last[0]).hypot(first[1] - last[1]) < EPS
    {
        out.pop();
    }
    if out.len() < 3 {
        return None;
    }
    if signed_area(&out) < 0.0 {
        out.reverse();
    }
    Some(out)
}

fn signed_area(points: &[Point]) -> f64 {
    let n = points.len();
    (0..n)
        .map(|i| {
            let (a, b) = (points[i], points[(i + 1) % n]);
            a[0] * b[1] - b[0] * a[1]
        })
        .sum::<f64>()
        / 2.0
}

/// Sutherland–Hodgman clip of a loop to an axis-aligned window
/// `[x0, y0, x1, y1]`. Pieces along the window border cancel in winding.
fn clip(points: &[Point], window: [f64; 4]) -> Vec<Point> {
    let mut out = points.to_vec();
    for side in 0..4 {
        if out.is_empty() {
            break;
        }
        let inside = |p: Point| match side {
            0 => p[0] >= window[0],
            1 => p[0] <= window[2],
            2 => p[1] >= window[1],
            _ => p[1] <= window[3],
        };
        let cut = |a: Point, b: Point| {
            let (k, v) = match side {
                0 => (0, window[0]),
                1 => (0, window[2]),
                2 => (1, window[1]),
                _ => (1, window[3]),
            };
            let t = (v - a[k]) / (b[k] - a[k]);
            let mut p = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
            p[k] = v;
            p
        };
        let input = std::mem::take(&mut out);
        let n = input.len();
        for i in 0..n {
            let (a, b) = (input[(i + n - 1) % n], input[i]);
            match (inside(a), inside(b)) {
                (true, true) => out.push(b),
                (true, false) => out.push(cut(a, b)),
                (false, true) => {
                    out.push(cut(a, b));
                    out.push(b);
                }
                (false, false) => {}
            }
        }
    }
    out
}

fn edges_of(loops: &[(Vec<Point>, bool)]) -> Vec<Edge> {
    let mut edges = Vec::new();
    for (points, fill) in loops {
        let n = points.len();
        for i in 0..n {
            let (a, b) = (points[i], points[(i + 1) % n]);
            if (a[1] - b[1]).abs() < EPS {
                continue;
            }
            let (lo, hi, dir) = if a[1] < b[1] { (a, b, 1) } else { (b, a, -1) };
            edges.push(Edge {
                lo,
                hi,
                dir,
                fill: *fill,
            });
        }
    }
    edges
}

/// Whether a point is in the region, from the tile's clipped edges.
fn inside(edges: &[Edge], p: Point) -> bool {
    let (mut fill, mut cut) = (0, 0);
    for e in edges {
        if e.lo[1] <= p[1] && p[1] < e.hi[1] && e.x_at(p[1]) > p[0] {
            if e.fill {
                fill += e.dir;
            } else {
                cut += e.dir;
            }
        }
    }
    fill != 0 && cut == 0
}

/// Top and bottom faces of a tile's part of the region.
fn faces(mesh: &mut Mesh, edges: &[Edge], window: [f64; 4], z0: f64, z1: f64) {
    if edges.is_empty() {
        return;
    }
    let mut ys: Vec<f64> = edges.iter().flat_map(|e| [e.lo[1], e.hi[1]]).collect();
    if edges.len() <= MAX_CROSSING_EDGES {
        for (i, a) in edges.iter().enumerate() {
            for b in &edges[i + 1..] {
                if let Some(y) = crossing(a, b) {
                    ys.push(y);
                }
            }
        }
    }
    ys.retain(|y| *y >= window[1] - EPS && *y <= window[3] + EPS);
    ys.sort_by(f64::total_cmp);
    ys.dedup_by(|a, b| (*a - *b).abs() < EPS);
    let mut span: Vec<(f64, f64, f64, &Edge)> = Vec::new();
    for w in ys.windows(2) {
        let (ya, yb) = (w[0], w[1]);
        if yb - ya < EPS {
            continue;
        }
        let ym = (ya + yb) / 2.0;
        span.clear();
        span.extend(
            edges
                .iter()
                .filter(|e| e.lo[1] <= ym && e.hi[1] > ym)
                .map(|e| (e.x_at(ym), e.x_at(ya), e.x_at(yb), e)),
        );
        span.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (mut fill, mut cut) = (0, 0);
        let mut from: Option<(f64, f64)> = None;
        for &(_, xa, xb, e) in &span {
            let was = fill != 0 && cut == 0;
            if e.fill {
                fill += e.dir;
            } else {
                cut += e.dir;
            }
            let now = fill != 0 && cut == 0;
            match (was, now) {
                (false, true) => from = Some((xa, xb)),
                (true, false) => {
                    if let Some((la, lb)) = from.take() {
                        trapezoid(mesh, [la, xa], [lb, xb], ya, yb, z0, z1);
                    }
                }
                _ => {}
            }
        }
    }
}

/// The height where two edges cross strictly inside both, if they do.
fn crossing(a: &Edge, b: &Edge) -> Option<f64> {
    let (p, r) = (a.lo, [a.hi[0] - a.lo[0], a.hi[1] - a.lo[1]]);
    let (q, s) = (b.lo, [b.hi[0] - b.lo[0], b.hi[1] - b.lo[1]]);
    let d = r[0] * s[1] - r[1] * s[0];
    if d.abs() < EPS * EPS {
        return None;
    }
    let qp = [q[0] - p[0], q[1] - p[1]];
    let t = (qp[0] * s[1] - qp[1] * s[0]) / d;
    let u = (qp[0] * r[1] - qp[1] * r[0]) / d;
    (t > EPS && t < 1.0 - EPS && u > EPS && u < 1.0 - EPS).then_some(p[1] + t * r[1])
}

fn vertex(mesh: &mut Mesh, p: Vec3, n: Vec3) -> u32 {
    mesh.positions.push(p);
    mesh.normals.push(n);
    u32::try_from(mesh.positions.len() - 1).unwrap_or(u32::MAX)
}

/// A slab trapezoid between heights `ya` and `yb`: left and right x at
/// each, as top (up) and bottom (down) faces.
fn trapezoid(mesh: &mut Mesh, a: [f64; 2], b: [f64; 2], ya: f64, yb: f64, z0: f64, z1: f64) {
    if a[1] - a[0] < EPS && b[1] - b[0] < EPS {
        return;
    }
    for (z, up) in [(z1, true), (z0, false)] {
        let n = Vec3::new(0.0, 0.0, if up { 1.0 } else { -1.0 });
        let q = [
            vertex(mesh, Vec3::new(a[0], ya, z), n),
            vertex(mesh, Vec3::new(a[1], ya, z), n),
            vertex(mesh, Vec3::new(b[1], yb, z), n),
            vertex(mesh, Vec3::new(b[0], yb, z), n),
        ];
        let face = u32::from(!up);
        // A trapezoid narrowing to a point has one triangle, not a second
        // of no area.
        let (low, high) = (a[1] - a[0] >= EPS, b[1] - b[0] >= EPS);
        if low {
            mesh.triangles.push(if up {
                [q[0], q[1], q[2]]
            } else {
                [q[0], q[2], q[1]]
            });
            mesh.tri_face.push(face);
        }
        if high {
            mesh.triangles.push(if up {
                [q[0], q[2], q[3]]
            } else {
                [q[0], q[3], q[2]]
            });
            mesh.tri_face.push(face);
        }
    }
}

/// A wall along a loop piece where the region's inside meets its outside,
/// facing out of the region.
fn wall(mesh: &mut Mesh, edges: &[Edge], p: Point, q: Point, z0: f64, z1: f64) {
    let d = [q[0] - p[0], q[1] - p[1]];
    let l = d[0].hypot(d[1]);
    if l < EPS {
        return;
    }
    let right = [d[1] / l, -d[0] / l];
    let m = [(p[0] + q[0]) / 2.0, (p[1] + q[1]) / 2.0];
    let probe = 1e-6;
    let at = |s: f64| [m[0] + right[0] * s, m[1] + right[1] * s];
    let (r, left) = (inside(edges, at(probe)), inside(edges, at(-probe)));
    if r == left {
        return;
    }
    // Facing right (out of the region on that side) keeps p → q order.
    let (a, b, n) = if left {
        (p, q, Vec3::new(right[0], right[1], 0.0))
    } else {
        (q, p, Vec3::new(-right[0], -right[1], 0.0))
    };
    let v = [
        vertex(mesh, Vec3::new(a[0], a[1], z0), n),
        vertex(mesh, Vec3::new(b[0], b[1], z0), n),
        vertex(mesh, Vec3::new(b[0], b[1], z1), n),
        vertex(mesh, Vec3::new(a[0], a[1], z1), n),
    ];
    mesh.triangles.push([v[0], v[1], v[2]]);
    mesh.triangles.push([v[0], v[2], v[3]]);
    mesh.tri_face.extend([2, 2]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(c: Point, h: f64) -> Vec<Point> {
        vec![
            [c[0] - h, c[1] - h],
            [c[0] + h, c[1] - h],
            [c[0] + h, c[1] + h],
            [c[0] - h, c[1] + h],
        ]
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} != {b}");
    }

    fn face_area(mesh: &Mesh, face: u32) -> f64 {
        mesh.triangles
            .iter()
            .zip(&mesh.tri_face)
            .filter(|(_, f)| **f == face)
            .map(|(t, _)| {
                let [a, b, c] = t.map(|i| mesh.positions[i as usize]);
                (b - a).cross(c - a).len() / 2.0
            })
            .sum()
    }

    #[test]
    fn a_slab_with_holes_is_closed_and_exact_across_tiles() {
        let board = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 6.0], [0.0, 6.0]];
        // One opening straddles tile edges.
        let region = Region {
            fills: vec![board.clone()],
            cuts: vec![square([2.0, 2.0], 0.5), square([4.0, 4.0], 1.0)],
        };
        for tile in [100.0, 4.0, 1.3] {
            let mesh = slab(&region, 0.0, 0.1, tile);
            near(mesh.measure().volume, (60.0 - 1.0 - 4.0) * 0.1);
            near(face_area(&mesh, 0), 55.0);
            near(face_area(&mesh, 1), 55.0);
            near(face_area(&mesh, 2), (32.0 + 4.0 + 8.0) * 0.1);
        }
        // Overlapping openings merge (nonzero winding): the union is open.
        let region = Region {
            fills: vec![board],
            cuts: vec![square([2.0, 2.0], 0.5), square([2.5, 2.2], 0.5)],
        };
        for tile in [100.0, 1.1] {
            let mesh = slab(&region, 0.0, 0.1, tile);
            near(face_area(&mesh, 0), 60.0 - (2.0 - 0.5 * 0.8));
        }
    }

    /// A cut sharing part of another cut's edge (a pour's spoke along a
    /// pad's side, either way round) stands one wall there: the slab stays
    /// closed and exact on any tiling.
    #[test]
    fn cuts_sharing_part_of_an_edge_stand_one_wall() {
        let rect =
            |x0: f64, y0: f64, x1: f64, y1: f64| vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
        let opening = rect(0.0, 0.0, 2.0, 2.0);
        let pad = rect(0.5, 0.5, 1.5, 1.5);
        // Inside the pad, its top edge along the pad's: the same way round,
        // exactly or short of it by a fill outline's rounding.
        let within = rect(0.8, 1.0, 1.2, 1.5);
        let short = rect(0.8, 1.0, 1.2, 1.5 - 1.2e-8);
        // Above the pad, its bottom edge along the pad's: the other way.
        let above = rect(0.8, 1.5, 1.2, 1.8);
        for (cut, area) in [(within, 3.0), (short, 3.0), (above, 3.0 - 0.12)] {
            let region = Region {
                fills: vec![opening.clone()],
                cuts: vec![pad.clone(), cut],
            };
            for tile in [100.0, 1.0, 0.3] {
                for by in [[0.0, 0.0], [29.0, 57.0]] {
                    let mesh = slab(&region.shifted(by), 0.0, 0.1, tile);
                    near(mesh.measure().volume, area * 0.1);
                    near(face_area(&mesh, 0), area);
                }
            }
        }
    }

    /// Overlapping fills cross inside wall pieces: the slab stays a closed
    /// solid of the union's volume whatever the tiling.
    #[test]
    fn crossing_fills_make_a_closed_union_on_any_tiling() {
        let bar = |a: Point, b: Point, h: f64| -> Vec<Point> {
            let d = [b[0] - a[0], b[1] - a[1]];
            let l = d[0].hypot(d[1]);
            let n = [-d[1] / l * h, d[0] / l * h];
            vec![
                [a[0] - n[0], a[1] - n[1]],
                [b[0] - n[0], b[1] - n[1]],
                [b[0] + n[0], b[1] + n[1]],
                [a[0] + n[0], a[1] + n[1]],
            ]
        };
        // Two round-ended strokes meeting at a corner share an edge of
        // their ends: the union is less than the two.
        let end = |c: Point, from: f64| -> Vec<Point> {
            let mut out = Vec::new();
            for k in 0..=4 {
                let a = std::f64::consts::PI * (from + k as f64 / 4.0);
                out.push([c[0] + 0.1 * a.cos(), c[1] + 0.1 * a.sin()]);
            }
            out
        };
        let mut along = end([1.0, 0.0], -0.5);
        along.extend(end([0.0, 0.0], 0.5));
        let mut up = end([1.0, 1.0], 0.0);
        up.extend(end([1.0, 0.0], 1.0));
        let one = slab(
            &Region {
                fills: vec![along.clone()],
                cuts: vec![],
            },
            0.0,
            1.0,
            1.0,
        );
        let both = slab(
            &Region {
                fills: vec![along, up],
                cuts: vec![],
            },
            0.0,
            1.0,
            1.0,
        );
        let (v1, v2) = (one.measure().volume, both.measure().volume);
        assert!(v2 < 2.0 * v1 && v2 > 1.8 * v1, "{v1} {v2}");
        near(face_area(&both, 0), v2);
        // A cross of two bars 0.2 wide, 2 long: 0.8 mm², its middle once.
        let region = Region {
            fills: vec![
                bar([-1.0, 0.0], [1.0, 0.0], 0.1),
                bar([0.0, -1.0], [0.0, 1.0], 0.1),
            ],
            cuts: vec![],
        };
        for tile in [100.0, 2.0, 0.3, 0.07] {
            let mesh = slab(&region, 0.0, 1.0, tile);
            near(mesh.measure().volume, 0.8 - 0.04);
            near(face_area(&mesh, 0), 0.76);
            near(face_area(&mesh, 2), 8.0);
        }
    }

    /// An opening reaching out past the fill (a moved part's pad over a
    /// small pour island): its walls stand inside the fill up to the
    /// fill's edge, so the slab stays closed whatever the tiling.
    #[test]
    fn an_opening_running_out_of_the_fill_keeps_its_walls() {
        let region = Region {
            fills: vec![square([0.5, 0.5], 0.5)],
            cuts: vec![vec![[0.5, 0.5], [0.8, 0.5], [0.8, 5.0], [0.5, 5.0]]],
        };
        for tile in [100.0, 0.3, 0.07] {
            let mesh = slab(&region, 0.0, 0.1, tile);
            near(mesh.measure().volume, (1.0 - 0.3 * 0.5) * 0.1);
            near(face_area(&mesh, 2), (4.0 - 0.3 + 0.5 + 0.3 + 0.5) * 0.1);
        }
    }

    /// A loop crossing a tile line a fraction of a micrometre from its
    /// corner: the sliver of wall between the line and the corner still
    /// stands, so the slab stays closed and exact.
    #[test]
    fn a_corner_just_past_a_tile_line_keeps_its_wall() {
        for delta in [1e-7, 3e-7, 6e-7, 2e-6] {
            for (apex, tile) in [([1.0 + delta, 2.0], 1.0), ([2.0, 1.0 + delta], 1.0)] {
                let fill = vec![[0.0, 0.0], [2.0, 0.0], apex];
                let region = Region {
                    fills: vec![fill.clone()],
                    cuts: vec![],
                };
                let mesh = slab(&region, 0.0, 1.0, tile);
                let area = signed_area(&fill).abs();
                assert!(
                    (mesh.measure().volume - area).abs() < 1e-12,
                    "{delta} {apex:?}: {} != {area}",
                    mesh.measure().volume
                );
            }
        }
    }

    /// A steep edge cut at a tile line: in the next tile, the clipped copy
    /// of that edge runs along the piece, parallel to rounding, and does
    /// not cut it (a cut there left a sliver of wall classified at the
    /// corner, and the slab open). From a fill tile of the ESP32 example.
    /// The outer loop of a fill tile of the ESP32 example (simplified to
    /// the model chord), mm.
    #[rustfmt::skip]
    const FILL_TILE: [[f64; 2]; 190] = [
        [0.305, 60.0], [0.305, 48.0], [3.195, 48.0], [3.195, 48.4501], [3.182362, 48.481328],
        [3.095, 48.495], [3.095, 51.505], [3.398754, 51.505], [3.429982, 51.517638],
        [3.44363, 51.548438], [3.333007, 51.757234], [3.295, 51.917597], [3.295, 52.082403],
        [3.333007, 52.242766], [3.406971, 52.390041], [3.512906, 52.516289],
        [3.592568, 52.575596], [3.6451, 52.614704], [3.796427, 52.67998], [3.958729, 52.708599],
        [4.123255, 52.699016], [4.281137, 52.651749], [4.423863, 52.569347],
        [4.543738, 52.45625], [4.6343, 52.318557], [4.690667, 52.163691], [4.709799, 52.0],
        [4.690667, 51.836309], [4.6343, 51.681443], [4.564011, 51.574573], [4.55741, 51.541538],
        [4.575643, 51.51321], [4.905, 51.505], [4.905, 51.287931], [4.917638, 51.256703],
        [4.948438, 51.243055], [4.980061, 51.25467], [5.074572, 51.349106],
        [5.195428, 51.418881], [5.330224, 51.455], [5.6501, 51.455], [5.681328, 51.467638],
        [5.694976, 51.498438], [5.695, 56.455], [5.8001, 56.455], [5.831328, 56.467638],
        [5.844976, 56.498438], [5.845, 57.367868], [6.387868, 56.825], [6.094516, 56.531648],
        [6.081371, 56.500631], [6.0935, 56.469201], [6.126265, 56.455], [6.423534, 56.455],
        [6.454762, 56.467638], [6.6, 56.612868], [6.744717, 56.468151], [6.775735, 56.455006],
        [7.073735, 56.455], [7.104963, 56.467638], [7.118611, 56.498438], [7.106996, 56.530061],
        [6.812132, 56.825], [7.355, 57.367868], [7.355, 56.4999], [7.367638, 56.468672],
        [7.398438, 56.455024], [7.505, 56.455], [7.505, 55.849807], [7.517638, 55.818579],
        [7.548438, 55.80493], [7.576712, 55.813791], [7.6451, 55.864704], [7.796427, 55.92998],
        [7.958729, 55.958599], [8.125754, 55.948268], [8.281137, 55.901749],
        [8.423863, 55.819347], [8.543738, 55.70625], [8.6343, 55.568557], [8.690667, 55.413691],
        [8.709799, 55.25], [8.698709, 55.155112], [8.707636, 55.122629], [8.736643, 55.105497],
        [9.0001, 55.105], [9.031328, 55.117638], [9.044976, 55.148438], [9.045, 56.642868],
        [9.487868, 56.2], [9.094616, 55.806748], [9.081471, 55.775731], [9.0936, 55.744301],
        [9.487868, 55.35], [9.319516, 55.181649], [9.306371, 55.150631], [9.3185, 55.119201],
        [9.349073, 55.105054], [9.648534, 55.105], [9.7, 55.137868], [9.750735, 55.105006],
        [10.048735, 55.105], [10.079963, 55.117638], [10.093611, 55.148438],
        [10.081996, 55.180061], [9.912132, 55.35], [10.305384, 55.743252],
        [10.318529, 55.774269], [10.3064, 55.805699], [9.912132, 56.2], [10.355, 56.642868],
        [10.355, 55.1499], [10.367638, 55.118672], [10.398438, 55.105024], [10.505, 55.105],
        [10.505, 48.0], [12.0, 48.0], [12.0, 55.753376], [11.9, 55.740211],
        [11.755116, 55.759285], [11.625221, 55.813089], [11.889216, 56.077085],
        [11.901588, 56.106278], [11.911616, 56.076252], [12.0, 55.987868], [12.0, 56.186674],
        [11.927443, 56.149983], [11.901771, 56.109632], [11.890233, 56.139532],
        [11.784363, 56.197555], [11.730788, 56.293614], [11.697617, 56.299493],
        [11.413089, 56.025221], [11.359285, 56.155116], [11.340211, 56.3],
        [11.359285, 56.444884], [11.415263, 56.577403], [11.675189, 56.312679],
        [11.706207, 56.299534], [11.737637, 56.311662], [11.784363, 56.402445],
        [11.892357, 56.462904], [11.900141, 56.488402], [11.910599, 56.4613], [12.0, 56.413326],
        [12.0, 56.612132], [11.900774, 56.498164], [11.780283, 56.631849],
        [11.749265, 56.644994], [11.451266, 56.645], [11.415587, 56.622317],
        [11.381441, 56.644962], [10.632132, 56.645], [11.075, 57.087868], [11.468252, 56.694616],
        [11.499269, 56.681471], [11.530699, 56.6936], [11.925, 57.087868], [12.0, 57.012868],
        [12.0, 57.587132], [11.925, 57.512132], [11.531748, 57.905384], [11.500731, 57.918529],
        [11.469301, 57.9064], [11.075, 57.512132], [10.605077, 57.996441], [10.187244, 58.0],
        [10.156016, 57.987362], [10.142868, 57.955], [9.7, 57.512132], [9.230077, 57.996441],
        [9.0, 58.0], [9.0, 60.0], [4.976013, 60.0], [4.889799, 59.791862], [4.761911, 59.583168],
        [4.602951, 59.397049], [4.416832, 59.238089], [4.208138, 59.110201],
        [3.982007, 59.016534], [3.744008, 58.959395], [3.5, 58.940192], [3.255992, 58.959395],
        [3.017993, 59.016534], [2.791862, 59.110201], [2.583168, 59.238089],
        [2.397049, 59.397049], [2.238089, 59.583168], [2.110201, 59.791862], [2.023986, 60.0],
    ];

    /// A steep edge cut at a tile line: in the next tile, the clipped copy
    /// of that edge runs along the piece, parallel to rounding, and does
    /// not cut it (a cut there left a sliver of wall classified at the
    /// corner, and the slab open).
    #[test]
    fn a_steep_edge_cut_at_a_tile_line_keeps_its_wall() {
        let fill = FILL_TILE.to_vec();
        let area = signed_area(&fill).abs();
        for tile in [100.0, 4.0, 1.0] {
            let mesh = slab(
                &Region {
                    fills: vec![fill.clone()],
                    cuts: vec![],
                },
                0.0,
                1.0,
                tile,
            );
            let volume = mesh.measure().volume;
            assert!((volume - area).abs() < 1e-9, "{tile}: {volume} != {area}");
        }
    }

    #[test]
    fn a_ring_is_the_disc_less_its_bore_either_way_round() {
        let ring = |n: usize, r: f64| -> Vec<Point> {
            (0..n)
                .map(|k| {
                    let a = std::f64::consts::TAU * k as f64 / n as f64;
                    [r * a.cos(), r * a.sin()]
                })
                .collect()
        };
        let mut bore = ring(64, 0.3);
        bore.reverse();
        let region = Region {
            fills: vec![ring(64, 1.0)],
            cuts: vec![bore.clone()],
        };
        let mesh = slab(&region, 0.0, 1.0, 10.0);
        let expected = signed_area(&ring(64, 1.0)) - signed_area(&ring(64, 0.3));
        near(mesh.measure().volume, expected);
        assert!(!mesh.contains(Vec3::new(0.0, 0.0, 0.5)));
        assert!(mesh.contains(Vec3::new(0.6, 0.1, 0.5)));
    }

    #[test]
    fn tiled_slab_matches_untiled_across_12mm_tile_boundaries() {
        let board = vec![[0.0, 0.0], [36.0, 0.0], [36.0, 24.0], [0.0, 24.0]];
        // Holes strictly inside tiles, straddling x=12, straddling y=12, and
        // straddling the (12, 12) 4-tile corner.
        let cuts = vec![
            square([5.0, 5.0], 0.5),
            square([12.0, 6.0], 0.7),
            square([18.0, 12.0], 0.6),
            square([12.0, 12.0], 0.8),
            square([24.0, 18.0], 0.5),
            square([30.0, 10.0], 0.4),
        ];
        let region = Region {
            fills: vec![board],
            cuts,
        };
        let untiled = slab(&region, 0.0, 1.6, 100.0);
        let untiled_vol = untiled.measure().volume;
        let untiled_top = face_area(&untiled, 0);
        let untiled_bot = face_area(&untiled, 1);

        let mut merged_cache = TileCache::default();
        let (merged, merged_stats) = tiled_slab_merged(
            &region,
            0.0,
            1.6,
            SPATIAL_TILE_MM,
            4.0,
            &TileCache::default(),
            &mut merged_cache,
        );
        assert!(merged_stats.total >= 6);
        assert_eq!(merged_stats.meshed, merged_stats.total);
        near(merged.measure().volume, untiled_vol);
        near(face_area(&merged, 0), untiled_top);
        near(face_area(&merged, 1), untiled_bot);

        let mut parts_cache = TileCache::default();
        let (parts, parts_stats) = tiled_slab_parts(
            &region,
            0.0,
            1.6,
            SPATIAL_TILE_MM,
            4.0,
            &TileCache::default(),
            &mut parts_cache,
        );
        assert_eq!(parts.len(), 6, "36x24 mm on 12 mm grid is 3x2 tiles");
        assert_eq!(parts_stats.meshed, 6);
        let parts_vol: f64 = parts.iter().map(|p| p.volume).sum();
        let parts_top: f64 = parts.iter().map(|p| face_area(&p.mesh, 0)).sum();
        let parts_bot: f64 = parts.iter().map(|p| face_area(&p.mesh, 1)).sum();
        near(parts_vol, untiled_vol);
        near(parts_top, untiled_top);
        near(parts_bot, untiled_bot);
        for p in &parts {
            assert!(p.volume > 0.0, "every closed tile has positive volume");
        }
    }

    #[test]
    fn local_edit_invalidates_only_touched_12mm_tiles() {
        let board = vec![[0.0, 0.0], [48.0, 0.0], [48.0, 48.0], [0.0, 48.0]];
        let mut cuts = Vec::new();
        for ix in 0..10 {
            for iy in 0..10 {
                cuts.push(square([3.0 + ix as f64 * 4.5, 3.0 + iy as f64 * 4.5], 0.3));
            }
        }
        let region_a = Region {
            fills: vec![board.clone()],
            cuts: cuts.clone(),
        };
        let mut cache_a = TileCache::default();
        let (parts_a, cold) = tiled_slab_parts(
            &region_a,
            0.0,
            1.6,
            SPATIAL_TILE_MM,
            4.0,
            &TileCache::default(),
            &mut cache_a,
        );
        assert_eq!(parts_a.len(), 16, "48x48 mm is 4x4 tiles");
        assert_eq!(cold.meshed, 16);
        assert_eq!(cold.reused, 0);

        // Move a single hole strictly inside tile (1, 1) ([12..24] x [12..24]).
        cuts[33] = square([16.8, 16.8], 0.3);
        let region_b = Region {
            fills: vec![board],
            cuts,
        };
        let mut cache_b = TileCache::default();
        let (parts_b, edited) = tiled_slab_parts(
            &region_b,
            0.0,
            1.6,
            SPATIAL_TILE_MM,
            4.0,
            &cache_a,
            &mut cache_b,
        );
        assert_eq!(parts_b.len(), 16);
        assert!(
            (1..=4).contains(&edited.meshed),
            "only 1-4 touched tiles should be re-meshed, got {edited:?}"
        );
        assert_eq!(edited.reused, 16 - edited.meshed);
        let shared_ptrs = parts_a
            .iter()
            .zip(&parts_b)
            .filter(|(a, b)| Arc::ptr_eq(&a.mesh, &b.mesh))
            .count();
        assert_eq!(shared_ptrs, edited.reused);
    }
}
