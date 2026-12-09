//! Pure-Rust deterministic DC-drop & current-density solver over copper pours
//! and planes (`Fill::computed` or `PlanArea` polygon masks).
//!
//! Discretizes the conducting copper mask onto a uniform Cartesian grid with
//! sheet resistance `R_sq = rho_Cu / t_foil`, models optional thermal spoke
//! series resistance at pad contacts and via-barrel resistance across layers,
//! and solves the resulting symmetric positive-definite sparse Laplacian with
//! Jacobi-preconditioned Conjugate Gradient (PCG) to deterministic tolerances
//! and counted iteration budgets.
//!
//! Requires authoritative current input (`current_a > 0.0`); never invents or
//! guesses load currents or uses hardcoded current-capacity lookup tables.
use super::fill::geom::{Region, RegionIndex};
use crate::geometry::{Bounds, Point, distance};
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Standard annealed copper resistivity at 20 °C (IEC 60028 / IACS), Ω·mm
/// (`1.7241e-8 Ω·m`).
pub const COPPER_RESISTIVITY_OHM_MM: f64 = 1.7241e-5;

/// Default maximum grid cells along the longer bounding-box axis.
const DEFAULT_MAX_GRID_AXIS: usize = 96;

/// Maximum grid cells along the longer bounding-box axis for full-field PDN
/// solves (including `wgpu` GPU compute backends up to `512×512`).
pub const MAX_PDN_GRID_AXIS: usize = 512;

/// Minimum grid cells along the shorter bounding-box axis when copper spans it.
const MIN_GRID_AXIS: usize = 8;

/// Maximum PCG iterations (deterministic counted budget).
const MAX_PCG_ITERS: usize = 2_000;

/// Relative residual convergence tolerance for Jacobi-PCG.
const PCG_REL_TOL: f64 = 1e-8;

/// Copper contact boundary for DC-drop analysis.
#[derive(Clone, Debug, PartialEq)]
pub struct DcContact {
    /// Contact centre on the board, mm.
    pub position: Point,
    /// Contact radius on the copper plane (pad/via land radius), mm.
    pub radius_mm: f64,
    /// Optional thermal-relief spoke geometry `(spoke_count, spoke_width_mm, spoke_length_mm)`.
    /// When present, adds series contact resistance `R_spoke = R_sq * len / (count * width)`.
    pub thermal_spokes: Option<(usize, f64, f64)>,
}

/// Optional via barrel stitching resistance in series with the plane branch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViaBarrelSpec {
    /// Number of parallel vias carrying this branch current.
    pub count: usize,
    /// Finished hole diameter, mm.
    pub drill_mm: f64,
    /// Plated copper barrel wall thickness, mm (e.g. `0.020` for 20 µm plating).
    pub plating_mm: f64,
    /// Span length between connected copper layers, mm.
    pub span_mm: f64,
}

impl ViaBarrelSpec {
    /// Equivalent DC resistance (Ω) of `count` identical parallel plated via
    /// barrels, using exact cylindrical shell cross-section
    /// `A = pi * (d_drill - t_plate) * t_plate` (bounded below by a thin cylinder).
    pub fn resistance_ohm(&self, resistivity_ohm_mm: f64) -> f64 {
        if self.count == 0
            || !self.drill_mm.is_finite()
            || !self.plating_mm.is_finite()
            || !self.span_mm.is_finite()
            || self.drill_mm <= 0.0
            || self.plating_mm <= 0.0
            || self.span_mm <= 0.0
        {
            return 0.0;
        }
        let eff_t = self.plating_mm.min(self.drill_mm * 0.5);
        let mean_d = (self.drill_mm - eff_t).max(eff_t);
        let area_mm2 = std::f64::consts::PI * mean_d * eff_t;
        let single_r = resistivity_ohm_mm * self.span_mm / area_mm2;
        single_r / (self.count as f64)
    }
}

/// Input specification for one two-terminal (or multi-sink) planar DC-drop solve.
#[derive(Clone, Debug)]
pub struct DcDropRequest {
    /// Conducting copper regions (outer CCW ring + CW hole rings) on the layer.
    pub regions: Vec<Region>,
    /// Copper foil thickness on the layer, mm.
    pub foil_thickness_mm: f64,
    /// Copper bulk resistivity, Ω·mm (default [`COPPER_RESISTIVITY_OHM_MM`]).
    pub resistivity_ohm_mm: f64,
    /// Source (voltage-entry) contacts held at reference potential.
    pub sources: Vec<DcContact>,
    /// Sink (load) contacts drawing `current_a` in total (split equally across
    /// sinks unless a single sink is provided).
    pub sinks: Vec<DcContact>,
    /// Authoritative total branch current, Amperes (must be finite and `> 0`).
    pub current_a: f64,
    /// Optional series via barrel stack transitioning into/out of the plane.
    pub via_barrels: Option<ViaBarrelSpec>,
    /// Maximum grid cells along the longer bounding axis (default 96).
    pub max_grid_axis: usize,
}

impl DcDropRequest {
    pub fn sheet_resistance_ohm_per_sq(&self) -> f64 {
        self.resistivity_ohm_mm / self.foil_thickness_mm
    }
}

/// Deterministic DC-drop solution over a copper pour or plane.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DcDropResult {
    /// Equivalent source-to-sink resistance including plane, thermal spokes,
    /// and optional via barrels, Ω.
    pub r_eq_ohm: f64,
    /// Plane-only copper resistance (excluding spokes & vias), Ω.
    pub r_plane_ohm: f64,
    /// Series thermal spoke contact resistance, Ω.
    pub r_spokes_ohm: f64,
    /// Series via barrel resistance, Ω.
    pub r_vias_ohm: f64,
    /// Total voltage drop `I * R_eq`, Volts.
    pub delta_v_v: f64,
    /// Peak current density hotspot location on the board (integer nanometres).
    pub hotspot: PointNm,
    /// Peak surface current density magnitude at `hotspot`, A/mm².
    pub j_max_a_per_mm2: f64,
    /// Grid dimensions `(nx, ny)` and active copper cell count.
    pub grid_nx: usize,
    pub grid_ny: usize,
    pub active_cells: usize,
    /// Jacobi-PCG iterations executed and whether relative tolerance converged.
    pub iterations: usize,
    pub converged: bool,
}

/// Full-grid 2D voltage-drop and current-density field over a copper pour or plane,
/// suitable for both CPU inspection and GPU heatmap overlays (`nx * ny` row-major).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DcDropField {
    /// Grid bounding box in integer nanometres `[min, max]`.
    pub bounds_nm: [PointNm; 2],
    pub nx: usize,
    pub ny: usize,
    /// Per-cell solved voltage relative to source reference (Volts), length `nx * ny`.
    pub voltage_v: Vec<f32>,
    /// Per-cell surface current density magnitude (A/mm²), length `nx * ny`.
    pub current_density_a_per_mm2: Vec<f32>,
    /// Per-cell active copper mask (`1` = reachable conducting copper, `0` = void), length `nx * ny`.
    pub mask: Vec<u8>,
    /// Minimum voltage across active copper cells, Volts.
    pub v_min: f32,
    /// Maximum voltage across active copper cells, Volts.
    pub v_max: f32,
    /// Peak current density across active copper cells, A/mm².
    pub j_max: f32,
}

/// Exported Cartesian finite-volume PDN conductance system ready for either
/// [`CpuPdnGridBackend`] or an external GPU compute solver (`wgpu`, up to `512×512`).
#[derive(Clone, Debug, PartialEq)]
pub struct DcGridSystem {
    /// Grid bounding box in millimetres `[min, max]`.
    pub bounds_mm: [Point; 2],
    /// Grid bounding box in integer nanometres `[min, max]`.
    pub bounds_nm: [PointNm; 2],
    pub nx: usize,
    pub ny: usize,
    /// Grid cell spacing in millimetres.
    pub dx_mm: f64,
    pub dy_mm: f64,
    /// Uniform horizontal and vertical adjacent-cell conductances, Siemens.
    pub gx_s: f64,
    pub gy_s: f64,
    /// Copper foil thickness (mm) and sheet resistance (Ω/sq).
    pub foil_thickness_mm: f64,
    pub sheet_resistance_ohm_per_sq: f64,
    /// Per-cell reachable conducting copper mask (`1` active, `0` inactive), length `nx * ny`.
    pub mask: Vec<u8>,
    /// Per-cell Dirichlet anchor flag (`1` fixed at `dirichlet_v[idx]`, `0` free), length `nx * ny`.
    pub is_dirichlet: Vec<u8>,
    /// Per-cell Dirichlet boundary potential (Volts, `0.0` at sources), length `nx * ny`.
    pub dirichlet_v: Vec<f64>,
    /// Per-cell diagonal conductance `sum(G_neighbors)` (Siemens), length `nx * ny`.
    pub diag_g: Vec<f64>,
    /// Per-cell injected current right-hand side (Amperes), length `nx * ny`.
    pub rhs_a: Vec<f64>,
    /// Linear cell indices (`iy * nx + ix`) covered by source contacts.
    pub source_cells: Vec<usize>,
    /// Linear cell indices (`iy * nx + ix`) covered by reachable sink contacts.
    pub sink_cells: Vec<usize>,
    /// Total copper cells inside the layer mask (for [`DcDropResult::active_cells`]).
    pub total_copper_cells: usize,
}

/// Solved nodal voltage field returned by a [`PdnGridBackend`].
#[derive(Clone, Debug, PartialEq)]
pub struct PdnGridSolution {
    /// Per-cell voltage (Volts), length `nx * ny` (`0.0` on masked-out cells).
    pub voltage_v: Vec<f64>,
    pub iterations: usize,
    pub converged: bool,
}

/// Pluggable solver backend for [`DcGridSystem`] (pure-Rust CPU Jacobi-PCG
/// default, or desktop `wgpu` GPU compute solver up to `512×512`).
pub trait PdnGridBackend: Send + Sync {
    fn solve_grid(&self, system: &DcGridSystem) -> PdnGridSolution;
}

/// Deterministic pure-Rust CPU Jacobi-preconditioned Conjugate Gradient backend.
#[derive(Clone, Copy, Debug, Default)]
pub struct CpuPdnGridBackend;

impl PdnGridBackend for CpuPdnGridBackend {
    fn solve_grid(&self, system: &DcGridSystem) -> PdnGridSolution {
        let total = system.nx * system.ny;
        let mut full_v = vec![0.0_f64; total];

        // Assign compact indices to active non-Dirichlet cells.
        let mut cell_to_free: Vec<Option<usize>> = vec![None; total];
        let mut free_to_cell: Vec<usize> = Vec::new();
        for idx in 0..total {
            if system.mask[idx] != 0 {
                if system.is_dirichlet[idx] != 0 {
                    full_v[idx] = system.dirichlet_v[idx];
                } else {
                    cell_to_free[idx] = Some(free_to_cell.len());
                    free_to_cell.push(idx);
                }
            }
        }
        let m = free_to_cell.len();
        if m == 0 {
            return PdnGridSolution {
                voltage_v: full_v,
                iterations: 0,
                converged: true,
            };
        }

        let nx = system.nx;
        let ny = system.ny;
        let mut diag = vec![0.0_f64; m];
        let mut rows: Vec<Vec<(usize, f64)>> = vec![Vec::with_capacity(4); m];
        let mut rhs = vec![0.0_f64; m];

        for (fi, &cell) in free_to_cell.iter().enumerate() {
            let ix = cell % nx;
            let iy = cell / nx;
            diag[fi] = system.diag_g[cell].max(1e-18);
            let mut b = system.rhs_a[cell];

            // 4-neighbor finite-volume stencil.
            if ix > 0 {
                let nb = cell - 1;
                if system.mask[nb] != 0 {
                    if let Some(fj) = cell_to_free[nb] {
                        rows[fi].push((fj, system.gx_s));
                    } else if system.is_dirichlet[nb] != 0 {
                        b += system.gx_s * system.dirichlet_v[nb];
                    }
                }
            }
            if ix + 1 < nx {
                let nb = cell + 1;
                if system.mask[nb] != 0 {
                    if let Some(fj) = cell_to_free[nb] {
                        rows[fi].push((fj, system.gx_s));
                    } else if system.is_dirichlet[nb] != 0 {
                        b += system.gx_s * system.dirichlet_v[nb];
                    }
                }
            }
            if iy > 0 {
                let nb = cell - nx;
                if system.mask[nb] != 0 {
                    if let Some(fj) = cell_to_free[nb] {
                        rows[fi].push((fj, system.gy_s));
                    } else if system.is_dirichlet[nb] != 0 {
                        b += system.gy_s * system.dirichlet_v[nb];
                    }
                }
            }
            if iy + 1 < ny {
                let nb = cell + nx;
                if system.mask[nb] != 0 {
                    if let Some(fj) = cell_to_free[nb] {
                        rows[fi].push((fj, system.gy_s));
                    } else if system.is_dirichlet[nb] != 0 {
                        b += system.gy_s * system.dirichlet_v[nb];
                    }
                }
            }
            rhs[fi] = b;
        }

        let iter_budget = MAX_PCG_ITERS.max((nx + ny) * 8);
        let (x, iterations, converged) = jacobi_pcg(&diag, &rows, &rhs, iter_budget, PCG_REL_TOL);
        for (fi, &cell) in free_to_cell.iter().enumerate() {
            full_v[cell] = x[fi];
        }

        PdnGridSolution {
            voltage_v: full_v,
            iterations,
            converged,
        }
    }
}

/// Build the full Cartesian [`DcGridSystem`] for `req` (supporting grid axes up
/// to [`MAX_PDN_GRID_AXIS`] = 512). Returns `None` if inputs are invalid, copper
/// is empty, or source and sink are electrically disconnected.
pub fn build_dc_grid_system(req: &DcDropRequest) -> Option<DcGridSystem> {
    build_dc_grid_system_capped(req, MAX_PDN_GRID_AXIS)
}

fn build_dc_grid_system_capped(req: &DcDropRequest, axis_cap: usize) -> Option<DcGridSystem> {
    if !req.current_a.is_finite()
        || req.current_a <= 0.0
        || !req.foil_thickness_mm.is_finite()
        || req.foil_thickness_mm <= 0.0
        || !req.resistivity_ohm_mm.is_finite()
        || req.resistivity_ohm_mm <= 0.0
        || req.regions.is_empty()
        || req.sources.is_empty()
        || req.sinks.is_empty()
    {
        return None;
    }

    let bounds = regions_bounds(&req.regions)?;
    let width_mm = (bounds.max[0] - bounds.min[0]).max(1e-6);
    let height_mm = (bounds.max[1] - bounds.min[1]).max(1e-6);
    let max_axis = req
        .max_grid_axis
        .clamp(MIN_GRID_AXIS, axis_cap.max(MIN_GRID_AXIS));
    let major = width_mm.max(height_mm);
    let h = major / (max_axis as f64);
    let nx = ((width_mm / h).round() as usize).clamp(MIN_GRID_AXIS, max_axis);
    let ny = ((height_mm / h).round() as usize).clamp(MIN_GRID_AXIS, max_axis);
    let dx = width_mm / (nx as f64);
    let dy = height_mm / (ny as f64);

    let index = RegionIndex::new(&req.regions);
    let total = nx * ny;
    let mut cell_to_node: Vec<Option<usize>> = vec![None; total];
    let mut node_coords: Vec<(usize, usize)> = Vec::new();
    for iy in 0..ny {
        let cy = bounds.min[1] + (iy as f64 + 0.5) * dy;
        for ix in 0..nx {
            let cx = bounds.min[0] + (ix as f64 + 0.5) * dx;
            if index.region_at([cx, cy]).is_some() {
                let nid = node_coords.len();
                cell_to_node[iy * nx + ix] = Some(nid);
                node_coords.push((ix, iy));
            }
        }
    }
    let n = node_coords.len();
    if n < 2 {
        return None;
    }

    let source_nodes = map_contacts_to_nodes(
        &req.sources,
        &bounds,
        nx,
        ny,
        dx,
        dy,
        &cell_to_node,
        &node_coords,
    );
    let sink_nodes = map_contacts_to_nodes(
        &req.sinks,
        &bounds,
        nx,
        ny,
        dx,
        dy,
        &cell_to_node,
        &node_coords,
    );
    if source_nodes.is_empty() || sink_nodes.is_empty() {
        return None;
    }

    // BFS over 4-neighbor active copper cells starting from source nodes.
    let mut visited = vec![false; n];
    let mut queue = VecDeque::new();
    for &s in &source_nodes {
        if !visited[s] {
            visited[s] = true;
            queue.push_back(s);
        }
    }
    while let Some(u) = queue.pop_front() {
        let (ix, iy) = node_coords[u];
        let neighbors = [
            (ix > 0).then(|| iy * nx + (ix - 1)),
            (ix + 1 < nx).then(|| iy * nx + (ix + 1)),
            (iy > 0).then(|| (iy - 1) * nx + ix),
            (iy + 1 < ny).then(|| (iy + 1) * nx + ix),
        ];
        for nb_cell in neighbors.into_iter().flatten() {
            if let Some(v) = cell_to_node[nb_cell]
                && !visited[v]
            {
                visited[v] = true;
                queue.push_back(v);
            }
        }
    }

    let active_sinks: Vec<usize> = sink_nodes.into_iter().filter(|&k| visited[k]).collect();
    if active_sinks.is_empty() {
        return None;
    }

    let r_sq = req.sheet_resistance_ohm_per_sq();
    let g_sheet = 1.0 / r_sq;
    let gx_s = g_sheet * (dy / dx);
    let gy_s = g_sheet * (dx / dy);

    let mut mask = vec![0u8; total];
    for (u, &(ix, iy)) in node_coords.iter().enumerate() {
        if visited[u] {
            mask[iy * nx + ix] = 1;
        }
    }

    let mut is_dirichlet = vec![0u8; total];
    let dirichlet_v = vec![0.0_f64; total];
    let mut source_cells = Vec::with_capacity(source_nodes.len());
    for &s in &source_nodes {
        let (ix, iy) = node_coords[s];
        let cell = iy * nx + ix;
        is_dirichlet[cell] = 1;
        source_cells.push(cell);
    }

    let mut sink_cells = Vec::with_capacity(active_sinks.len());
    let mut free_sink_cells = Vec::new();
    for &sk in &active_sinks {
        let (ix, iy) = node_coords[sk];
        let cell = iy * nx + ix;
        sink_cells.push(cell);
        if is_dirichlet[cell] == 0 {
            free_sink_cells.push(cell);
        }
    }

    let mut diag_g = vec![0.0_f64; total];
    for iy in 0..ny {
        for ix in 0..nx {
            let cell = iy * nx + ix;
            if mask[cell] == 0 {
                continue;
            }
            let mut sum_g = 0.0_f64;
            if ix > 0 && mask[cell - 1] != 0 {
                sum_g += gx_s;
            }
            if ix + 1 < nx && mask[cell + 1] != 0 {
                sum_g += gx_s;
            }
            if iy > 0 && mask[cell - nx] != 0 {
                sum_g += gy_s;
            }
            if iy + 1 < ny && mask[cell + nx] != 0 {
                sum_g += gy_s;
            }
            diag_g[cell] = sum_g.max(1e-18);
        }
    }

    let mut rhs_a = vec![0.0_f64; total];
    if !free_sink_cells.is_empty() {
        let i_per_sink = req.current_a / (free_sink_cells.len() as f64);
        for &cell in &free_sink_cells {
            rhs_a[cell] += i_per_sink;
        }
    }

    let bounds_nm = [
        PointNm::new(
            Nm::from_mm_f64_rounded(bounds.min[0]).unwrap_or(Nm::ZERO),
            Nm::from_mm_f64_rounded(bounds.min[1]).unwrap_or(Nm::ZERO),
        ),
        PointNm::new(
            Nm::from_mm_f64_rounded(bounds.max[0]).unwrap_or(Nm::ZERO),
            Nm::from_mm_f64_rounded(bounds.max[1]).unwrap_or(Nm::ZERO),
        ),
    ];

    Some(DcGridSystem {
        bounds_mm: [bounds.min, bounds.max],
        bounds_nm,
        nx,
        ny,
        dx_mm: dx,
        dy_mm: dy,
        gx_s,
        gy_s,
        foil_thickness_mm: req.foil_thickness_mm,
        sheet_resistance_ohm_per_sq: r_sq,
        mask,
        is_dirichlet,
        dirichlet_v,
        diag_g,
        rhs_a,
        source_cells,
        sink_cells,
        total_copper_cells: n,
    })
}

/// Solve both summary [`DcDropResult`] and full-grid [`DcDropField`] over masked
/// copper `regions` using the pure-Rust [`CpuPdnGridBackend`].
pub fn solve_dc_drop_field(req: &DcDropRequest) -> Option<(DcDropResult, DcDropField)> {
    let backend = CpuPdnGridBackend;
    solve_dc_drop_field_with_backend(req, &backend)
}

/// Solve both summary [`DcDropResult`] and full-grid [`DcDropField`] over masked
/// copper `regions` using a caller-supplied [`PdnGridBackend`] (CPU or GPU).
pub fn solve_dc_drop_field_with_backend(
    req: &DcDropRequest,
    backend: &dyn PdnGridBackend,
) -> Option<(DcDropResult, DcDropField)> {
    let system = build_dc_grid_system(req)?;
    let solution = backend.solve_grid(&system);
    assemble_dc_drop_field(req, &system, &solution)
}

/// Convert a solved [`DcGridSystem`] + [`PdnGridSolution`] into the paired
/// [`DcDropResult`] summary and dense [`DcDropField`] arrays.
pub fn assemble_dc_drop_field(
    req: &DcDropRequest,
    system: &DcGridSystem,
    solution: &PdnGridSolution,
) -> Option<(DcDropResult, DcDropField)> {
    let nx = system.nx;
    let ny = system.ny;
    let total = nx * ny;
    if solution.voltage_v.len() != total || system.sink_cells.is_empty() {
        return None;
    }

    let v_sink_avg: f64 = system
        .sink_cells
        .iter()
        .map(|&cell| solution.voltage_v[cell])
        .sum::<f64>()
        / (system.sink_cells.len() as f64);
    let r_plane_ohm = (v_sink_avg / req.current_a).max(0.0);

    let r_sq = system.sheet_resistance_ohm_per_sq;
    let r_src_spokes = contacts_spoke_resistance(&req.sources, r_sq);
    let r_snk_spokes = contacts_spoke_resistance(&req.sinks, r_sq);
    let r_spokes_ohm = r_src_spokes + r_snk_spokes;

    let r_vias_ohm = req
        .via_barrels
        .map_or(0.0, |vb| vb.resistance_ohm(req.resistivity_ohm_mm));

    let r_eq_ohm = r_plane_ohm + r_spokes_ohm + r_vias_ohm;
    let delta_v_v = req.current_a * r_eq_ohm;

    let mut voltage_f32 = vec![0.0_f32; total];
    let mut j_f32 = vec![0.0_f32; total];
    let mut v_min = f32::INFINITY;
    let mut v_max = f32::NEG_INFINITY;
    let mut j_max_f64 = 0.0_f64;
    let mut best_pt = [
        0.5 * (system.bounds_mm[0][0] + system.bounds_mm[1][0]),
        0.5 * (system.bounds_mm[0][1] + system.bounds_mm[1][1]),
    ];

    for iy in 0..ny {
        for ix in 0..nx {
            let cell = iy * nx + ix;
            if system.mask[cell] == 0 {
                continue;
            }
            let vu = solution.voltage_v[cell];
            let vf = if vu.is_finite() { vu as f32 } else { 0.0 };
            voltage_f32[cell] = vf;
            v_min = v_min.min(vf);
            v_max = v_max.max(vf);

            let mut jx_sum = 0.0_f64;
            let mut jx_cnt = 0usize;
            if ix > 0 && system.mask[cell - 1] != 0 {
                let i_edge = system.gx_s * (vu - solution.voltage_v[cell - 1]);
                jx_sum += i_edge / (system.dy_mm * system.foil_thickness_mm);
                jx_cnt += 1;
            }
            if ix + 1 < nx && system.mask[cell + 1] != 0 {
                let i_edge = system.gx_s * (solution.voltage_v[cell + 1] - vu);
                jx_sum += i_edge / (system.dy_mm * system.foil_thickness_mm);
                jx_cnt += 1;
            }
            let mut jy_sum = 0.0_f64;
            let mut jy_cnt = 0usize;
            if iy > 0 && system.mask[cell - nx] != 0 {
                let i_edge = system.gy_s * (vu - solution.voltage_v[cell - nx]);
                jy_sum += i_edge / (system.dx_mm * system.foil_thickness_mm);
                jy_cnt += 1;
            }
            if iy + 1 < ny && system.mask[cell + nx] != 0 {
                let i_edge = system.gy_s * (solution.voltage_v[cell + nx] - vu);
                jy_sum += i_edge / (system.dx_mm * system.foil_thickness_mm);
                jy_cnt += 1;
            }
            let jx = if jx_cnt > 0 {
                jx_sum / (jx_cnt as f64)
            } else {
                0.0
            };
            let jy = if jy_cnt > 0 {
                jy_sum / (jy_cnt as f64)
            } else {
                0.0
            };
            let j_mag = jx.hypot(jy);
            let jf = if j_mag.is_finite() { j_mag as f32 } else { 0.0 };
            j_f32[cell] = jf;
            if j_mag > j_max_f64 {
                j_max_f64 = j_mag;
                best_pt = [
                    system.bounds_mm[0][0] + (ix as f64 + 0.5) * system.dx_mm,
                    system.bounds_mm[0][1] + (iy as f64 + 0.5) * system.dy_mm,
                ];
            }
        }
    }

    if !v_min.is_finite() {
        v_min = 0.0;
    }
    if !v_max.is_finite() {
        v_max = 0.0;
    }

    let hotspot = PointNm::new(
        Nm::from_mm_f64_rounded(best_pt[0]).unwrap_or(Nm::ZERO),
        Nm::from_mm_f64_rounded(best_pt[1]).unwrap_or(Nm::ZERO),
    );

    let result = DcDropResult {
        r_eq_ohm,
        r_plane_ohm,
        r_spokes_ohm,
        r_vias_ohm,
        delta_v_v,
        hotspot,
        j_max_a_per_mm2: j_max_f64,
        grid_nx: nx,
        grid_ny: ny,
        active_cells: system.total_copper_cells,
        iterations: solution.iterations,
        converged: solution.converged,
    };
    let field = DcDropField {
        bounds_nm: system.bounds_nm,
        nx,
        ny,
        voltage_v: voltage_f32,
        current_density_a_per_mm2: j_f32,
        mask: system.mask.clone(),
        v_min,
        v_max,
        j_max: j_max_f64 as f32,
    };
    Some((result, field))
}

/// Solve DC resistance, voltage drop, and current-density hotspot over masked
/// copper `regions`. Returns `None` if inputs are invalid, copper is empty, or
/// source and sink are electrically disconnected in the copper mask.
pub fn solve_dc_drop(req: &DcDropRequest) -> Option<DcDropResult> {
    if !req.current_a.is_finite()
        || req.current_a <= 0.0
        || !req.foil_thickness_mm.is_finite()
        || req.foil_thickness_mm <= 0.0
        || !req.resistivity_ohm_mm.is_finite()
        || req.resistivity_ohm_mm <= 0.0
        || req.regions.is_empty()
        || req.sources.is_empty()
        || req.sinks.is_empty()
    {
        return None;
    }

    let bounds = regions_bounds(&req.regions)?;
    let width_mm = (bounds.max[0] - bounds.min[0]).max(1e-6);
    let height_mm = (bounds.max[1] - bounds.min[1]).max(1e-6);
    let max_axis = req.max_grid_axis.clamp(MIN_GRID_AXIS, 160);
    let major = width_mm.max(height_mm);
    let h = major / (max_axis as f64);
    let nx = ((width_mm / h).round() as usize).clamp(MIN_GRID_AXIS, max_axis);
    let ny = ((height_mm / h).round() as usize).clamp(MIN_GRID_AXIS, max_axis);
    let dx = width_mm / (nx as f64);
    let dy = height_mm / (ny as f64);

    let index = RegionIndex::new(&req.regions);
    let mut cell_to_node: Vec<Option<usize>> = vec![None; nx * ny];
    let mut node_coords: Vec<(usize, usize)> = Vec::new();
    for iy in 0..ny {
        let cy = bounds.min[1] + (iy as f64 + 0.5) * dy;
        for ix in 0..nx {
            let cx = bounds.min[0] + (ix as f64 + 0.5) * dx;
            if index.region_at([cx, cy]).is_some() {
                let nid = node_coords.len();
                cell_to_node[iy * nx + ix] = Some(nid);
                node_coords.push((ix, iy));
            }
        }
    }
    let n = node_coords.len();
    if n < 2 {
        return None;
    }

    // Map source & sink contacts onto active copper cells (nearest active cell fallback).
    let source_nodes = map_contacts_to_nodes(
        &req.sources,
        &bounds,
        nx,
        ny,
        dx,
        dy,
        &cell_to_node,
        &node_coords,
    );
    let sink_nodes = map_contacts_to_nodes(
        &req.sinks,
        &bounds,
        nx,
        ny,
        dx,
        dy,
        &cell_to_node,
        &node_coords,
    );
    if source_nodes.is_empty() || sink_nodes.is_empty() {
        return None;
    }

    // Build sparse 4-neighbor finite-volume conductance graph:
    // Conductance between adjacent horizontal cells (width dy, spacing dx):
    //   G_x = (1 / R_sq) * (dy / dx)
    // Conductance between adjacent vertical cells (width dx, spacing dy):
    //   G_y = (1 / R_sq) * (dx / dy)
    let r_sq = req.sheet_resistance_ohm_per_sq();
    let g_sheet = 1.0 / r_sq;
    let gx = g_sheet * (dy / dx);
    let gy = g_sheet * (dx / dy);

    let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::with_capacity(4); n];
    for (u, &(ix, iy)) in node_coords.iter().enumerate() {
        if ix + 1 < nx
            && let Some(v) = cell_to_node[iy * nx + (ix + 1)]
        {
            adj[u].push((v, gx));
            adj[v].push((u, gx));
        }
        if iy + 1 < ny
            && let Some(v) = cell_to_node[(iy + 1) * nx + ix]
        {
            adj[u].push((v, gy));
            adj[v].push((u, gy));
        }
    }

    // Restrict to the connected component reachable from source nodes so the
    // Laplacian is strictly positive-definite with Dirichlet anchors.
    let mut visited = vec![false; n];
    let mut queue = VecDeque::new();
    for &s in &source_nodes {
        if !visited[s] {
            visited[s] = true;
            queue.push_back(s);
        }
    }
    while let Some(u) = queue.pop_front() {
        for &(v, _) in &adj[u] {
            if !visited[v] {
                visited[v] = true;
                queue.push_back(v);
            }
        }
    }
    let active_sinks: Vec<usize> = sink_nodes.into_iter().filter(|&k| visited[k]).collect();
    if active_sinks.is_empty() {
        return None;
    }

    // Identify Dirichlet source nodes (V = 0.0 V) and build reduced free-node system.
    // Note: if source and sink overlap completely, plane resistance is 0.
    let mut is_dirichlet = vec![false; n];
    for &s in &source_nodes {
        is_dirichlet[s] = true;
    }
    let free_sinks: Vec<usize> = active_sinks
        .iter()
        .copied()
        .filter(|&k| !is_dirichlet[k])
        .collect();

    let (potentials, iterations, converged) = if free_sinks.is_empty() {
        (vec![0.0; n], 0, true)
    } else {
        // Assign compact unknown indices to visited non-Dirichlet nodes.
        let mut full_to_free: Vec<Option<usize>> = vec![None; n];
        let mut free_to_full: Vec<usize> = Vec::new();
        for u in 0..n {
            if visited[u] && !is_dirichlet[u] {
                full_to_free[u] = Some(free_to_full.len());
                free_to_full.push(u);
            }
        }
        let m = free_to_full.len();
        let mut diag = vec![0.0_f64; m];
        let mut rows: Vec<Vec<(usize, f64)>> = vec![Vec::with_capacity(4); m];
        for (fi, &u) in free_to_full.iter().enumerate() {
            let mut sum_g = 0.0;
            for &(v, g) in &adj[u] {
                if !visited[v] {
                    continue;
                }
                sum_g += g;
                if let Some(fj) = full_to_free[v] {
                    rows[fi].push((fj, g));
                }
            }
            diag[fi] = sum_g.max(1e-18);
        }

        // Inject +I at sinks (so V_sink > V_source = 0); total injected current = req.current_a.
        let mut rhs = vec![0.0_f64; m];
        let i_per_sink = req.current_a / (free_sinks.len() as f64);
        for &sk in &free_sinks {
            if let Some(fi) = full_to_free[sk] {
                rhs[fi] += i_per_sink;
            }
        }

        let (x, iters, conv) = jacobi_pcg(&diag, &rows, &rhs, MAX_PCG_ITERS, PCG_REL_TOL);
        let mut full_v = vec![0.0_f64; n];
        for (fi, &u) in free_to_full.iter().enumerate() {
            full_v[u] = x[fi];
        }
        (full_v, iters, conv)
    };

    // Average sink potential relative to V_source = 0 gives equivalent plane drop.
    let v_sink_avg: f64 =
        active_sinks.iter().map(|&k| potentials[k]).sum::<f64>() / (active_sinks.len() as f64);
    let r_plane_ohm = (v_sink_avg / req.current_a).max(0.0);

    // Thermal spoke series resistance at sources and sinks (parallel across contacts).
    let r_src_spokes = contacts_spoke_resistance(&req.sources, r_sq);
    let r_snk_spokes = contacts_spoke_resistance(&req.sinks, r_sq);
    let r_spokes_ohm = r_src_spokes + r_snk_spokes;

    let r_vias_ohm = req
        .via_barrels
        .map_or(0.0, |vb| vb.resistance_ohm(req.resistivity_ohm_mm));

    let r_eq_ohm = r_plane_ohm + r_spokes_ohm + r_vias_ohm;
    let delta_v_v = req.current_a * r_eq_ohm;

    // Evaluate cell-centre current density J = |I_cell| / (w_cell * t_foil), A/mm²,
    // and locate deterministic peak hotspot.
    let mut j_max = 0.0_f64;
    let mut best_pt = [
        0.5 * (bounds.min[0] + bounds.max[0]),
        0.5 * (bounds.min[1] + bounds.max[1]),
    ];
    for (u, &(ix, iy)) in node_coords.iter().enumerate() {
        if !visited[u] {
            continue;
        }
        let vu = potentials[u];
        // Compute x-component and y-component current densities (A/mm²) from
        // neighbouring cells using central/one-sided differences.
        let mut jx_sum = 0.0_f64;
        let mut jx_cnt = 0usize;
        if ix > 0
            && let Some(vl) = cell_to_node[iy * nx + (ix - 1)].filter(|&v| visited[v])
        {
            let i_edge = gx * (vu - potentials[vl]);
            jx_sum += i_edge / (dy * req.foil_thickness_mm);
            jx_cnt += 1;
        }
        if ix + 1 < nx
            && let Some(vr) = cell_to_node[iy * nx + (ix + 1)].filter(|&v| visited[v])
        {
            let i_edge = gx * (potentials[vr] - vu);
            jx_sum += i_edge / (dy * req.foil_thickness_mm);
            jx_cnt += 1;
        }
        let mut jy_sum = 0.0_f64;
        let mut jy_cnt = 0usize;
        if iy > 0
            && let Some(vb) = cell_to_node[(iy - 1) * nx + ix].filter(|&v| visited[v])
        {
            let i_edge = gy * (vu - potentials[vb]);
            jy_sum += i_edge / (dx * req.foil_thickness_mm);
            jy_cnt += 1;
        }
        if iy + 1 < ny
            && let Some(vt) = cell_to_node[(iy + 1) * nx + ix].filter(|&v| visited[v])
        {
            let i_edge = gy * (potentials[vt] - vu);
            jy_sum += i_edge / (dx * req.foil_thickness_mm);
            jy_cnt += 1;
        }
        let jx = if jx_cnt > 0 {
            jx_sum / jx_cnt as f64
        } else {
            0.0
        };
        let jy = if jy_cnt > 0 {
            jy_sum / jy_cnt as f64
        } else {
            0.0
        };
        let j_mag = jx.hypot(jy);
        if j_mag > j_max {
            j_max = j_mag;
            best_pt = [
                bounds.min[0] + (ix as f64 + 0.5) * dx,
                bounds.min[1] + (iy as f64 + 0.5) * dy,
            ];
        }
    }

    let hotspot = PointNm::new(
        Nm::from_mm_f64_rounded(best_pt[0]).unwrap_or(Nm::ZERO),
        Nm::from_mm_f64_rounded(best_pt[1]).unwrap_or(Nm::ZERO),
    );

    Some(DcDropResult {
        r_eq_ohm,
        r_plane_ohm,
        r_spokes_ohm,
        r_vias_ohm,
        delta_v_v,
        hotspot,
        j_max_a_per_mm2: j_max,
        grid_nx: nx,
        grid_ny: ny,
        active_cells: n,
        iterations,
        converged,
    })
}

/// Convenience helper for solving a `PlanArea` polygon (single outer CCW ring)
/// or computed `Fill` regions with default grid sizing.
pub fn solve_polygon_dc_drop(
    outer_ring: Vec<Point>,
    holes: Vec<Vec<Point>>,
    foil_thickness_mm: f64,
    sources: Vec<DcContact>,
    sinks: Vec<DcContact>,
    current_a: f64,
    via_barrels: Option<ViaBarrelSpec>,
) -> Option<DcDropResult> {
    let mut region = Vec::with_capacity(1 + holes.len());
    region.push(outer_ring);
    region.extend(holes);
    solve_dc_drop(&DcDropRequest {
        regions: vec![region],
        foil_thickness_mm,
        resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
        sources,
        sinks,
        current_a,
        via_barrels,
        max_grid_axis: DEFAULT_MAX_GRID_AXIS,
    })
}

/// Deterministic Jacobi-preconditioned Conjugate Gradient solver for symmetric
/// positive-definite matrix `A x = b`, where `A_ii = diag[i]` and off-diagonal
/// entries are `A_ij = -g` stored in `rows[i]`.
fn jacobi_pcg(
    diag: &[f64],
    rows: &[Vec<(usize, f64)>],
    b: &[f64],
    max_iters: usize,
    rel_tol: f64,
) -> (Vec<f64>, usize, bool) {
    let m = diag.len();
    let mut x = vec![0.0_f64; m];
    let mut r = b.to_vec();
    let b_norm = dot(&r, &r).sqrt();
    if b_norm <= 1e-30 {
        return (x, 0, true);
    }
    let tol = (rel_tol * b_norm).max(1e-24);

    let mut z: Vec<f64> = (0..m).map(|i| r[i] / diag[i]).collect();
    let mut p = z.clone();
    let mut rz = dot(&r, &z);
    let mut ap = vec![0.0_f64; m];

    for iter in 1..=max_iters {
        // ap = A * p
        for i in 0..m {
            let mut acc = diag[i] * p[i];
            for &(j, g) in &rows[i] {
                acc -= g * p[j];
            }
            ap[i] = acc;
        }
        let pap = dot(&p, &ap);
        if !pap.is_finite() || pap <= 1e-30 {
            return (x, iter, true);
        }
        let alpha = rz / pap;
        for i in 0..m {
            x[i] += alpha * p[i];
            r[i] -= alpha * ap[i];
        }
        let r_norm = dot(&r, &r).sqrt();
        if r_norm <= tol {
            return (x, iter, true);
        }
        for i in 0..m {
            z[i] = r[i] / diag[i];
        }
        let rz_new = dot(&r, &z);
        if !rz_new.is_finite() || rz.abs() <= 1e-30 {
            return (x, iter, false);
        }
        let beta = rz_new / rz;
        for i in 0..m {
            p[i] = z[i] + beta * p[i];
        }
        rz = rz_new;
    }

    (x, max_iters, false)
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum()
}

fn regions_bounds(regions: &[Region]) -> Option<Bounds> {
    let mut min = [f64::INFINITY; 2];
    let mut max = [f64::NEG_INFINITY; 2];
    let mut any = false;
    for region in regions {
        for ring in region {
            for &p in ring {
                if p[0].is_finite() && p[1].is_finite() {
                    min[0] = min[0].min(p[0]);
                    min[1] = min[1].min(p[1]);
                    max[0] = max[0].max(p[0]);
                    max[1] = max[1].max(p[1]);
                    any = true;
                }
            }
        }
    }
    any.then_some(Bounds { min, max })
}

#[allow(clippy::too_many_arguments)]
fn map_contacts_to_nodes(
    contacts: &[DcContact],
    bounds: &Bounds,
    nx: usize,
    ny: usize,
    dx: f64,
    dy: f64,
    cell_to_node: &[Option<usize>],
    node_coords: &[(usize, usize)],
) -> Vec<usize> {
    let mut nodes = Vec::new();
    for c in contacts {
        let r = c.radius_mm.max(0.0);
        let ix0 = (((c.position[0] - r - bounds.min[0]) / dx).floor() as isize)
            .clamp(0, nx as isize - 1) as usize;
        let ix1 = (((c.position[0] + r - bounds.min[0]) / dx).ceil() as isize)
            .clamp(0, nx as isize - 1) as usize;
        let iy0 = (((c.position[1] - r - bounds.min[1]) / dy).floor() as isize)
            .clamp(0, ny as isize - 1) as usize;
        let iy1 = (((c.position[1] + r - bounds.min[1]) / dy).ceil() as isize)
            .clamp(0, ny as isize - 1) as usize;
        let mut found = false;
        for iy in iy0..=iy1 {
            let cy = bounds.min[1] + (iy as f64 + 0.5) * dy;
            for ix in ix0..=ix1 {
                let cx = bounds.min[0] + (ix as f64 + 0.5) * dx;
                if let Some(nid) = cell_to_node[iy * nx + ix]
                    && distance([cx, cy], c.position) <= r + 0.5 * dx.hypot(dy)
                {
                    nodes.push(nid);
                    found = true;
                }
            }
        }
        if !found {
            // Deterministic nearest active copper cell to `c.position`.
            let nearest = node_coords
                .iter()
                .enumerate()
                .min_by(|(ia, (xa, ya)), (ib, (xb, yb))| {
                    let pa = [
                        bounds.min[0] + (*xa as f64 + 0.5) * dx,
                        bounds.min[1] + (*ya as f64 + 0.5) * dy,
                    ];
                    let pb = [
                        bounds.min[0] + (*xb as f64 + 0.5) * dx,
                        bounds.min[1] + (*yb as f64 + 0.5) * dy,
                    ];
                    distance(pa, c.position)
                        .total_cmp(&distance(pb, c.position))
                        .then(ia.cmp(ib))
                })
                .map(|(idx, _)| idx);
            if let Some(nid) = nearest {
                nodes.push(nid);
            }
        }
    }
    nodes.sort_unstable();
    nodes.dedup();
    nodes
}

fn contacts_spoke_resistance(contacts: &[DcContact], r_sq: f64) -> f64 {
    let mut g_total = 0.0_f64;
    let mut any_spokes = false;
    for c in contacts {
        if let Some((count, width_mm, len_mm)) = c.thermal_spokes
            && count > 0
            && width_mm > 0.0
            && len_mm > 0.0
        {
            any_spokes = true;
            let r_one = r_sq * len_mm / (count as f64 * width_mm);
            g_total += 1.0 / r_one;
        }
    }
    if any_spokes && g_total > 0.0 {
        1.0 / g_total
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Analytical verification on a uniform rectangular copper bar of length L,
    /// width W, thickness t: `R_analytic = rho * L / (W * t)` within `< 2%`,
    /// plus uniform current density `J = I / (W * t)`.
    #[test]
    fn rectangular_bar_matches_analytical_resistance_within_2_percent() -> crate::Result<()> {
        let length_mm = 40.0;
        let width_mm = 10.0;
        let foil_mm = 0.035; // 1 oz Cu
        let current_a = 2.0;

        let rect = vec![
            [0.0, 0.0],
            [length_mm, 0.0],
            [length_mm, width_mm],
            [0.0, width_mm],
        ];
        // Full-width bar contacts on left (x=0) and right (x=L) edges.
        let mut sources = Vec::new();
        let mut sinks = Vec::new();
        let n_pts = 20;
        for i in 0..n_pts {
            let y = (i as f64 + 0.5) * width_mm / n_pts as f64;
            sources.push(DcContact {
                position: [0.2, y],
                radius_mm: 0.3,
                thermal_spokes: None,
            });
            sinks.push(DcContact {
                position: [length_mm - 0.2, y],
                radius_mm: 0.3,
                thermal_spokes: None,
            });
        }

        let res = solve_dc_drop(&DcDropRequest {
            regions: vec![vec![rect]],
            foil_thickness_mm: foil_mm,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            sources,
            sinks,
            current_a,
            via_barrels: None,
            max_grid_axis: 80,
        })
        .ok_or_else(|| crate::Error::Invalid("dc_drop solve failed on rectangle".into()))?;

        assert!(res.converged, "PCG must converge");
        // Effective centre-to-centre distance between left/right edge cells is L - dx.
        let dx = length_mm / res.grid_nx as f64;
        let analytic_r = COPPER_RESISTIVITY_OHM_MM * (length_mm - dx) / (width_mm * foil_mm);
        let rel_err = (res.r_eq_ohm - analytic_r).abs() / analytic_r;
        assert!(
            rel_err < 0.02,
            "DC-drop resistance {:.6} Ω vs analytical {:.6} Ω (rel err {:.4} >= 2%)",
            res.r_eq_ohm,
            analytic_r,
            rel_err
        );
        let analytic_dv = current_a * analytic_r;
        assert!((res.delta_v_v - analytic_dv).abs() / analytic_dv < 0.02);

        // Current density matches I / (W * t) closely.
        let analytic_j = current_a / (width_mm * foil_mm);
        assert!(
            (res.j_max_a_per_mm2 - analytic_j).abs() / analytic_j < 0.05,
            "J_max {:.3} vs analytical {:.3} A/mm²",
            res.j_max_a_per_mm2,
            analytic_j
        );
        Ok(())
    }

    #[test]
    fn thermal_spokes_and_via_barrels_add_exact_series_resistance() -> crate::Result<()> {
        let rect = vec![[0.0, 0.0], [20.0, 0.0], [20.0, 10.0], [0.0, 10.0]];
        let foil_mm = 0.035;
        let base = solve_polygon_dc_drop(
            rect.clone(),
            Vec::new(),
            foil_mm,
            vec![DcContact {
                position: [1.0, 5.0],
                radius_mm: 0.5,
                thermal_spokes: None,
            }],
            vec![DcContact {
                position: [19.0, 5.0],
                radius_mm: 0.5,
                thermal_spokes: None,
            }],
            1.0,
            None,
        )
        .ok_or_else(|| crate::Error::Invalid("base solve failed".into()))?;

        let with_extras = solve_polygon_dc_drop(
            rect,
            Vec::new(),
            foil_mm,
            vec![DcContact {
                position: [1.0, 5.0],
                radius_mm: 0.5,
                thermal_spokes: Some((4, 0.25, 0.25)),
            }],
            vec![DcContact {
                position: [19.0, 5.0],
                radius_mm: 0.5,
                thermal_spokes: None,
            }],
            1.0,
            Some(ViaBarrelSpec {
                count: 2,
                drill_mm: 0.3,
                plating_mm: 0.020,
                span_mm: 1.6,
            }),
        )
        .ok_or_else(|| crate::Error::Invalid("extras solve failed".into()))?;

        assert!(with_extras.r_spokes_ohm > 0.0);
        assert!(with_extras.r_vias_ohm > 0.0);
        assert!(
            (with_extras.r_eq_ohm
                - (base.r_plane_ohm + with_extras.r_spokes_ohm + with_extras.r_vias_ohm))
                .abs()
                < 1e-12
        );
        Ok(())
    }

    #[test]
    fn solve_dc_drop_field_matches_analytical_bar_and_emits_valid_field_arrays() -> crate::Result<()>
    {
        let length_mm = 40.0;
        let width_mm = 10.0;
        let foil_mm = 0.035;
        let current_a = 2.0;

        let rect = vec![
            [0.0, 0.0],
            [length_mm, 0.0],
            [length_mm, width_mm],
            [0.0, width_mm],
        ];
        let mut sources = Vec::new();
        let mut sinks = Vec::new();
        let n_pts = 20;
        for i in 0..n_pts {
            let y = (i as f64 + 0.5) * width_mm / n_pts as f64;
            sources.push(DcContact {
                position: [0.2, y],
                radius_mm: 0.3,
                thermal_spokes: None,
            });
            sinks.push(DcContact {
                position: [length_mm - 0.2, y],
                radius_mm: 0.3,
                thermal_spokes: None,
            });
        }

        let req = DcDropRequest {
            regions: vec![vec![rect]],
            foil_thickness_mm: foil_mm,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            sources,
            sinks,
            current_a,
            via_barrels: None,
            max_grid_axis: 80,
        };
        let legacy = solve_dc_drop(&req)
            .ok_or_else(|| crate::Error::Invalid("legacy solve_dc_drop failed".into()))?;
        let (res, field) = solve_dc_drop_field(&req)
            .ok_or_else(|| crate::Error::Invalid("solve_dc_drop_field failed".into()))?;

        assert!(res.converged);
        let dx = length_mm / res.grid_nx as f64;
        let analytic_r = COPPER_RESISTIVITY_OHM_MM * (length_mm - dx) / (width_mm * foil_mm);
        let rel_err = (res.r_eq_ohm - analytic_r).abs() / analytic_r;
        assert!(
            rel_err < 0.02,
            "field DC-drop resistance {:.6} Ω vs analytical {:.6} Ω (rel err {:.4} >= 2%)",
            res.r_eq_ohm,
            analytic_r,
            rel_err
        );

        // Matches legacy solve_dc_drop closely.
        assert!((res.r_eq_ohm - legacy.r_eq_ohm).abs() < 1e-10);
        assert_eq!(field.nx, res.grid_nx);
        assert_eq!(field.ny, res.grid_ny);
        let expected_len = field.nx * field.ny;
        assert_eq!(field.voltage_v.len(), expected_len);
        assert_eq!(field.current_density_a_per_mm2.len(), expected_len);
        assert_eq!(field.mask.len(), expected_len);
        assert!(field.mask.iter().all(|&m| m == 1));
        assert!(field.v_min.is_finite() && field.v_max.is_finite() && field.j_max.is_finite());
        assert!(field.v_min <= field.v_max);
        assert!((f64::from(field.j_max) - res.j_max_a_per_mm2).abs() < 1e-4);
        assert!(field.bounds_nm[1].x_nm > field.bounds_nm[0].x_nm);
        assert!(field.bounds_nm[1].y_nm > field.bounds_nm[0].y_nm);

        // Verify custom PdnGridBackend plug-in path and fine-grid system builder (> 160 cells).
        let mut fine_req = req.clone();
        fine_req.max_grid_axis = 256;
        let fine_sys = build_dc_grid_system(&fine_req)
            .ok_or_else(|| crate::Error::Invalid("fine grid system build failed".into()))?;
        assert_eq!(fine_sys.nx, 256);
        assert_eq!(fine_sys.mask.len(), fine_sys.nx * fine_sys.ny);
        assert_eq!(fine_sys.diag_g.len(), fine_sys.nx * fine_sys.ny);
        assert_eq!(fine_sys.rhs_a.len(), fine_sys.nx * fine_sys.ny);
        assert_eq!(fine_sys.is_dirichlet.len(), fine_sys.nx * fine_sys.ny);

        let backend = CpuPdnGridBackend;
        let (res2, field2) = solve_dc_drop_field_with_backend(&req, &backend)
            .ok_or_else(|| crate::Error::Invalid("with_backend failed".into()))?;
        assert_eq!(res, res2);
        assert_eq!(field, field2);
        Ok(())
    }
}
