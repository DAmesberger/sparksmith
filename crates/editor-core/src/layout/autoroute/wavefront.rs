//! Large-board multi-net Manhattan / portal wavefront congestion pre-pass
//! (`WavefrontBackend` + deterministic pure-Rust [`CpuWavefrontBackend`]).
//!
//! Accumulates multi-net L-route / bounding-box demand across a uniform board
//! grid and across every [`RouteSpace`] portal, emitting per-portal prior
//! congestion penalties that warm-start [`super::topo::PortalPricing`] inside
//! PathFinder v2 (`global.rs`) automatically on large boards (500+ nets) or
//! when explicitly enabled.
//!
//! Exposes [`WavefrontBackend`] so desktop GPU compute (`wgpu`) accelerates
//! the 500+-net accumulation in parallel while CLI, CI, and WASM run the exact
//! deterministic pure-Rust [`CpuWavefrontBackend`].
use super::global::GlobalTask;
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::route_space::RouteSpace;
use std::collections::BTreeMap;

/// Automatic activation threshold (number of scheduled global routing tasks)
/// above which `global.rs` runs the wavefront congestion pre-pass automatically.
pub const LARGE_BOARD_NET_THRESHOLD: usize = 64;

/// Maximum grid cells along the longer board axis for wavefront accumulation.
pub const MAX_WAVEFRONT_GRID_AXIS: usize = 128;

/// Minimum grid cells along each board axis.
const MIN_WAVEFRONT_GRID_AXIS: usize = 16;

/// Congestion ratio (`demand / clear_width`) above which a portal receives a
/// positive prior warm-start penalty.
const CONGESTION_RATIO_THRESHOLD: f64 = 0.65;

/// Default prior scaling multiplier converting excess congestion ratio into
/// PathFinder history penalty units (mm-equivalent).
const DEFAULT_WARM_SCALE: f64 = 1.25;

/// Maximum prior penalty emitted per portal so the pre-pass guides without
/// ever blocking feasible paths.
const MAX_PORTAL_PRIOR: f64 = 8.0;

/// Maximum number of top hotspots retained in [`WavefrontCongestionMap::hotspots`].
const MAX_HOTSPOTS: usize = 64;

/// One net connection flattened for GPU/CPU wavefront congestion accumulation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WavefrontNet {
    pub net: Id,
    pub start: [f32; 2],
    pub end: [f32; 2],
    /// Track width (or differential pair envelope `2w + gap`), mm.
    pub width_mm: f32,
    /// Relative routing weight (e.g. `1.5` for pairs/high priority, `1.0` standard).
    pub weight: f32,
    /// Bitmask of allowed `RouteSpace` layer indices (`bit li == 1` means allowed).
    pub allowed_layer_mask: u64,
}

/// One triangulated free-space portal flattened for GPU/CPU wavefront scoring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WavefrontPortal {
    pub layer_idx: u32,
    pub portal_id: u32,
    pub a: [f32; 2],
    pub b: [f32; 2],
    pub clear_width_mm: f32,
    pub is_constraint: bool,
}

/// Complete GPU-buffer-friendly input to [`WavefrontBackend`].
#[derive(Clone, Debug, PartialEq)]
pub struct WavefrontProblem {
    pub board_min_mm: [f32; 2],
    pub board_max_mm: [f32; 2],
    pub grid_nx: usize,
    pub grid_ny: usize,
    pub num_layers: usize,
    /// Portal counts per layer (`portal_counts[li]` = `space.layers[li].portals.len()`).
    pub portal_counts: Vec<usize>,
    pub nets: Vec<WavefrontNet>,
    pub portals: Vec<WavefrontPortal>,
}

/// One identified congestion hotspot portal sorted by severity.
#[derive(Clone, Debug, PartialEq)]
pub struct WavefrontHotspot {
    pub layer_idx: usize,
    pub portal_id: u32,
    pub midpoint: Point,
    /// Estimated `demand_mm / clear_width_mm`.
    pub congestion_ratio: f64,
    /// Warm-start prior penalty added to PathFinder `base_portal_history`, mm.
    pub prior_penalty: f64,
}

/// Output of [`WavefrontBackend::compute_wavefront_congestion`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WavefrontCongestionMap {
    pub grid_nx: usize,
    pub grid_ny: usize,
    /// Row-major `grid_nx * grid_ny` accumulated Manhattan wavefront demand (mm).
    pub cell_demand: Vec<f32>,
    /// Per-portal prior congestion penalties indexed `[layer_idx][portal_id]`.
    pub portal_scores: Vec<Vec<f64>>,
    /// Peak grid cell demand (mm).
    pub max_cell_demand: f32,
    /// Top congested portals sorted deterministically by descending congestion ratio.
    pub hotspots: Vec<WavefrontHotspot>,
}

/// Pluggable multi-net wavefront / congestion pre-pass backend.
///
/// Desktop builds may supply a `wgpu` compute implementation while CLI, CI,
/// and WASM run [`CpuWavefrontBackend`].
pub trait WavefrontBackend: Send + Sync {
    fn compute_wavefront_congestion(&self, problem: &WavefrontProblem) -> WavefrontCongestionMap;
}

/// Deterministic pure-Rust CPU implementation of [`WavefrontBackend`].
#[derive(Clone, Copy, Debug, Default)]
pub struct CpuWavefrontBackend;

impl WavefrontBackend for CpuWavefrontBackend {
    fn compute_wavefront_congestion(&self, problem: &WavefrontProblem) -> WavefrontCongestionMap {
        let nx = problem.grid_nx.max(1);
        let ny = problem.grid_ny.max(1);
        let bw = (problem.board_max_mm[0] - problem.board_min_mm[0]).max(1e-3);
        let bh = (problem.board_max_mm[1] - problem.board_min_mm[1]).max(1e-3);
        let inv_dx = (nx as f32) / bw;
        let inv_dy = (ny as f32) / bh;
        let cell_pitch = (bw / nx as f32).max(bh / ny as f32).max(0.1);

        // 1. Accumulate deterministic 2-branch L-shaped Manhattan demand onto the grid.
        let mut raw_grid = vec![0.0_f32; nx * ny];
        for net in &problem.nets {
            let demand = (net.width_mm.max(0.05) * net.weight.max(0.1)) * 0.5;
            let x0 = (((net.start[0] - problem.board_min_mm[0]) * inv_dx).floor() as isize)
                .clamp(0, nx as isize - 1) as usize;
            let y0 = (((net.start[1] - problem.board_min_mm[1]) * inv_dy).floor() as isize)
                .clamp(0, ny as isize - 1) as usize;
            let x1 = (((net.end[0] - problem.board_min_mm[0]) * inv_dx).floor() as isize)
                .clamp(0, nx as isize - 1) as usize;
            let y1 = (((net.end[1] - problem.board_min_mm[1]) * inv_dy).floor() as isize)
                .clamp(0, ny as isize - 1) as usize;

            let (xa, xb) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
            let (ya, yb) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };

            // Branch 1: horizontal along y0, then vertical along x1.
            for x in xa..=xb {
                raw_grid[y0 * nx + x] += demand;
            }
            for y in ya..=yb {
                if y != y0 {
                    raw_grid[y * nx + x1] += demand;
                }
            }
            // Branch 2: vertical along x0, then horizontal along y1.
            for y in ya..=yb {
                raw_grid[y * nx + x0] += demand;
            }
            for x in xa..=xb {
                if x != x0 {
                    raw_grid[y1 * nx + x] += demand;
                }
            }
        }

        // 2. Two deterministic 5-point wavefront diffusion passes modeling local detour spread.
        let mut grid = raw_grid;
        let mut next = vec![0.0_f32; nx * ny];
        for _ in 0..2 {
            for iy in 0..ny {
                for ix in 0..nx {
                    let idx = iy * nx + ix;
                    let c = grid[idx];
                    let l = if ix > 0 { grid[idx - 1] } else { c };
                    let r = if ix + 1 < nx { grid[idx + 1] } else { c };
                    let b = if iy > 0 { grid[idx - nx] } else { c };
                    let t = if iy + 1 < ny { grid[idx + nx] } else { c };
                    next[idx] = 0.5 * c + 0.125 * (l + r + b + t);
                }
            }
            std::mem::swap(&mut grid, &mut next);
        }

        let max_cell_demand = grid
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .fold(0.0_f32, f32::max);

        // 3. Score every non-constraint portal by combining direct net-segment /
        //    L-arm crossings with the smoothed wavefront grid demand at the portal.
        let mut portal_scores: Vec<Vec<f64>> = problem
            .portal_counts
            .iter()
            .map(|&cnt| vec![0.0_f64; cnt])
            .collect();

        // Precompute per-net AABBs and per-layer sharing divisor for fast O(1) rejection.
        struct NetBox {
            min_x: f32,
            max_x: f32,
            min_y: f32,
            max_y: f32,
            start: [f32; 2],
            end: [f32; 2],
            per_layer_demand: f64,
            mask: u64,
        }
        let num_layers = problem.num_layers.max(1);
        let net_boxes: Vec<NetBox> = problem
            .nets
            .iter()
            .map(|net| {
                let allowed_cnt = if net.allowed_layer_mask == 0 {
                    num_layers
                } else {
                    (net.allowed_layer_mask.count_ones() as usize).clamp(1, num_layers)
                };
                let per_layer_demand =
                    f64::from(net.width_mm.max(0.05) * net.weight.max(0.1)) / (allowed_cnt as f64);
                NetBox {
                    min_x: net.start[0].min(net.end[0]),
                    max_x: net.start[0].max(net.end[0]),
                    min_y: net.start[1].min(net.end[1]),
                    max_y: net.start[1].max(net.end[1]),
                    start: net.start,
                    end: net.end,
                    per_layer_demand,
                    mask: net.allowed_layer_mask,
                }
            })
            .collect();

        let mut hotspots: Vec<WavefrontHotspot> = Vec::new();

        for portal in &problem.portals {
            if portal.is_constraint || portal.clear_width_mm <= 0.0 {
                continue;
            }
            let li = portal.layer_idx as usize;
            let pid = portal.portal_id as usize;
            if portal_scores
                .get(li)
                .and_then(|row| row.get(pid))
                .is_none()
            {
                continue;
            }
            let layer_bit = if li < 64 { 1u64 << li } else { u64::MAX };

            let pmin_x = portal.a[0].min(portal.b[0]);
            let pmax_x = portal.a[0].max(portal.b[0]);
            let pmin_y = portal.a[1].min(portal.b[1]);
            let pmax_y = portal.a[1].max(portal.b[1]);

            let mut direct_demand = 0.0_f64;
            for nb in &net_boxes {
                if nb.mask != 0 && (nb.mask & layer_bit) == 0 {
                    continue;
                }
                if nb.max_x < pmin_x
                    || nb.min_x > pmax_x
                    || nb.max_y < pmin_y
                    || nb.min_y > pmax_y
                {
                    continue;
                }
                // Count straight-line crossing as full demand, or L-arm crossing as 0.5 demand.
                if segments_cross_f32(nb.start, nb.end, portal.a, portal.b) {
                    direct_demand += nb.per_layer_demand;
                } else {
                    let corner_hv = [nb.end[0], nb.start[1]];
                    let corner_vh = [nb.start[0], nb.end[1]];
                    let hit_hv = segments_cross_f32(nb.start, corner_hv, portal.a, portal.b)
                        || segments_cross_f32(corner_hv, nb.end, portal.a, portal.b);
                    let hit_vh = segments_cross_f32(nb.start, corner_vh, portal.a, portal.b)
                        || segments_cross_f32(corner_vh, nb.end, portal.a, portal.b);
                    if hit_hv {
                        direct_demand += 0.5 * nb.per_layer_demand;
                    }
                    if hit_vh {
                        direct_demand += 0.5 * nb.per_layer_demand;
                    }
                }
            }

            // Sample wavefront grid at portal midpoint and blend gently with direct demand.
            let mid_x = 0.5 * (portal.a[0] + portal.b[0]);
            let mid_y = 0.5 * (portal.a[1] + portal.b[1]);
            let gx = (((mid_x - problem.board_min_mm[0]) * inv_dx).floor() as isize)
                .clamp(0, nx as isize - 1) as usize;
            let gy = (((mid_y - problem.board_min_mm[1]) * inv_dy).floor() as isize)
                .clamp(0, ny as isize - 1) as usize;
            let portal_len = (portal.b[0] - portal.a[0]).hypot(portal.b[1] - portal.a[1]);
            let grid_demand = f64::from(grid[gy * nx + gx])
                * f64::from((portal_len / cell_pitch).clamp(0.25, 2.0))
                / (num_layers as f64);

            let effective_demand = direct_demand + 0.35 * grid_demand;
            let ratio = effective_demand / f64::from(portal.clear_width_mm.max(0.05));
            if ratio > CONGESTION_RATIO_THRESHOLD {
                let prior = ((ratio - CONGESTION_RATIO_THRESHOLD) * DEFAULT_WARM_SCALE)
                    .clamp(0.0, MAX_PORTAL_PRIOR);
                if prior > 0.0 {
                    portal_scores[li][pid] = prior;
                    hotspots.push(WavefrontHotspot {
                        layer_idx: li,
                        portal_id: portal.portal_id,
                        midpoint: [f64::from(mid_x), f64::from(mid_y)],
                        congestion_ratio: ratio,
                        prior_penalty: prior,
                    });
                }
            }
        }

        hotspots.sort_by(|a, b| {
            b.congestion_ratio
                .total_cmp(&a.congestion_ratio)
                .then(a.layer_idx.cmp(&b.layer_idx))
                .then(a.portal_id.cmp(&b.portal_id))
        });
        hotspots.truncate(MAX_HOTSPOTS);

        WavefrontCongestionMap {
            grid_nx: nx,
            grid_ny: ny,
            cell_demand: grid,
            portal_scores,
            max_cell_demand,
            hotspots,
        }
    }
}

/// Build a flat [`WavefrontProblem`] from a [`RouteSpace`], scheduled
/// [`GlobalTask`]s, and board size.
pub fn build_wavefront_problem(
    space: &RouteSpace,
    tasks: &[GlobalTask],
    board_size: Point,
) -> WavefrontProblem {
    let mut min_x = 0.0_f64;
    let mut min_y = 0.0_f64;
    let mut max_x = board_size[0].max(1.0);
    let mut max_y = board_size[1].max(1.0);
    for t in tasks {
        min_x = min_x.min(t.start[0]).min(t.end[0]);
        min_y = min_y.min(t.start[1]).min(t.end[1]);
        max_x = max_x.max(t.start[0]).max(t.end[0]);
        max_y = max_y.max(t.start[1]).max(t.end[1]);
    }
    let width = (max_x - min_x).max(1.0);
    let height = (max_y - min_y).max(1.0);
    let major = width.max(height);
    let axis = MAX_WAVEFRONT_GRID_AXIS;
    let step = major / (axis as f64);
    let grid_nx = ((width / step).round() as usize).clamp(MIN_WAVEFRONT_GRID_AXIS, axis);
    let grid_ny = ((height / step).round() as usize).clamp(MIN_WAVEFRONT_GRID_AXIS, axis);

    let layer_to_idx: BTreeMap<crate::model::CopperLayer, usize> = space
        .layers
        .iter()
        .enumerate()
        .map(|(li, ls)| (ls.layer, li))
        .collect();

    let nets: Vec<WavefrontNet> = tasks
        .iter()
        .map(|t| {
            let mut mask = 0u64;
            for l in &t.params.allowed_layers {
                if let Some(&li) = layer_to_idx.get(l)
                    && li < 64
                {
                    mask |= 1u64 << li;
                }
            }
            let weight = if t.is_pair {
                1.5_f32
            } else if t.priority > 0 {
                1.2_f32
            } else {
                1.0_f32
            };
            WavefrontNet {
                net: t.net,
                start: [t.start[0] as f32, t.start[1] as f32],
                end: [t.end[0] as f32, t.end[1] as f32],
                width_mm: (t.width.max(0.1) + 0.15) as f32,
                weight,
                allowed_layer_mask: mask,
            }
        })
        .collect();

    let portal_counts: Vec<usize> = space.layers.iter().map(|ls| ls.portals.len()).collect();
    let total_portals: usize = portal_counts.iter().sum();
    let mut portals = Vec::with_capacity(total_portals);
    for (li, ls) in space.layers.iter().enumerate() {
        for p in &ls.portals {
            portals.push(WavefrontPortal {
                layer_idx: li as u32,
                portal_id: p.id,
                a: [p.a[0] as f32, p.a[1] as f32],
                b: [p.b[0] as f32, p.b[1] as f32],
                clear_width_mm: p.clear_width_mm as f32,
                is_constraint: p.is_constraint,
            });
        }
    }

    WavefrontProblem {
        board_min_mm: [min_x as f32, min_y as f32],
        board_max_mm: [max_x as f32, max_y as f32],
        grid_nx,
        grid_ny,
        num_layers: space.layers.len(),
        portal_counts,
        nets,
        portals,
    }
}

/// Compute multi-net Manhattan / portal wavefront congestion using the pure-Rust
/// [`CpuWavefrontBackend`].
pub fn compute_wavefront_congestion(
    space: &RouteSpace,
    tasks: &[GlobalTask],
    board_size: Point,
) -> WavefrontCongestionMap {
    let problem = build_wavefront_problem(space, tasks, board_size);
    compute_wavefront_congestion_with_backend(&problem, &CpuWavefrontBackend)
}

/// Compute multi-net Manhattan / portal wavefront congestion on a caller-supplied
/// [`WavefrontBackend`] (CPU or desktop `wgpu` GPU compute).
pub fn compute_wavefront_congestion_with_backend(
    problem: &WavefrontProblem,
    backend: &dyn WavefrontBackend,
) -> WavefrontCongestionMap {
    backend.compute_wavefront_congestion(problem)
}

fn segments_cross_f32(a1: [f32; 2], a2: [f32; 2], b1: [f32; 2], b2: [f32; 2]) -> bool {
    let eps = 1e-5_f32;
    let cross = |o: [f32; 2], a: [f32; 2], b: [f32; 2]| {
        (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
    };
    let d1 = cross(a1, a2, b1);
    let d2 = cross(a1, a2, b2);
    let d3 = cross(b1, b2, a1);
    let d4 = cross(b1, b2, a2);
    ((d1 > eps && d2 < -eps) || (d1 < -eps && d2 > eps))
        && ((d3 > eps && d4 < -eps) || (d3 < -eps && d4 > eps))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::layout::autoroute::global::{AutorouteBrief, solve_global_with_wavefront};
    use crate::layout::autoroute::profile::RoutingProfile;

    #[test]
    fn wavefront_identifies_bottleneck_hotspot_deterministically_at_500_nets() {
        // 512 nets crossing a central narrow bottleneck at x = 50, y in [48, 52]
        // plus one uncongested peripheral portal near the corner.
        let mut nets = Vec::with_capacity(512);
        for i in 0..512usize {
            let y = 48.2 + ((i % 36) as f32) * 0.1;
            nets.push(WavefrontNet {
                net: (i + 1) as Id,
                start: [10.0, y],
                end: [90.0, y],
                width_mm: 0.25,
                weight: 1.0,
                allowed_layer_mask: 0b11,
            });
        }
        let problem = WavefrontProblem {
            board_min_mm: [0.0, 0.0],
            board_max_mm: [100.0, 100.0],
            grid_nx: 64,
            grid_ny: 64,
            num_layers: 2,
            portal_counts: vec![2, 1],
            nets,
            portals: vec![
                // Portal 0 on layer 0: narrow central bottleneck directly in the 512-net path.
                WavefrontPortal {
                    layer_idx: 0,
                    portal_id: 0,
                    a: [50.0, 48.0],
                    b: [50.0, 52.0],
                    clear_width_mm: 4.0,
                    is_constraint: false,
                },
                // Portal 1 on layer 0: wide peripheral portal with zero crossing nets.
                WavefrontPortal {
                    layer_idx: 0,
                    portal_id: 1,
                    a: [5.0, 5.0],
                    b: [5.0, 20.0],
                    clear_width_mm: 15.0,
                    is_constraint: false,
                },
                // Portal 0 on layer 1: wider central portal sharing half the demand.
                WavefrontPortal {
                    layer_idx: 1,
                    portal_id: 0,
                    a: [50.0, 46.0],
                    b: [50.0, 54.0],
                    clear_width_mm: 8.0,
                    is_constraint: false,
                },
            ],
        };

        let backend = CpuWavefrontBackend;
        let map_a = compute_wavefront_congestion_with_backend(&problem, &backend);
        let map_b = compute_wavefront_congestion_with_backend(&problem, &backend);

        assert_eq!(map_a, map_b, "CPU wavefront must be bit-identical");
        assert_eq!(map_a.cell_demand.len(), 64 * 64);
        assert!(map_a.max_cell_demand > 0.0);
        assert!(!map_a.hotspots.is_empty());

        // Narrowest central portal (layer 0, portal 0) must be ranked #1 hotspot.
        assert_eq!(map_a.hotspots[0].layer_idx, 0);
        assert_eq!(map_a.hotspots[0].portal_id, 0);
        assert!(map_a.portal_scores[0][0] > 0.0);
        assert_eq!(
            map_a.portal_scores[0][1], 0.0,
            "peripheral portal must have zero congestion prior"
        );
        assert!(
            map_a.hotspots[0].congestion_ratio > map_a.hotspots[1].congestion_ratio,
            "narrow bottleneck must exceed wider layer-1 portal congestion ratio"
        );
    }

    #[test]
    fn global_router_warm_start_with_wavefront_backend_converges_cleanly() {
        let Ok(engine) = Engine::demo() else {
            return;
        };
        let mut bare = engine.project().clone();
        bare.tracks.clear();
        bare.vias.clear();

        let backend = CpuWavefrontBackend;
        let plan = solve_global_with_wavefront(
            &bare,
            &AutorouteBrief::default(),
            &RoutingProfile::default(),
            None,
            Some(&backend),
            true,
        );
        assert!(
            plan.converged && plan.cuts_by_net.is_empty(),
            "demo board must converge cleanly with wavefront pre-pass enabled"
        );
    }
}
