//! Thin adapters bridging `apps/sparksmith/src/gpu_compute` (`wgpu` Metal/Vulkan/DX12)
//! to `sparksmith-core`'s pluggable compute backend traits (`PdnGridBackend`,
//! `WavefrontBackend`, `FlowStepBackend`) with seamless deterministic CPU fallback.
#![allow(dead_code)]

use super::GpuComputeContext;
use super::pdn_pcg::{MAX_PDN_GRID_DIM, PdnGridInput, WgpuPdnSolver};
use super::wavefront::{WavefrontGridInput, WavefrontNet, WgpuWavefrontEngine};
use crate::pcb_renderer::{PdnHeatmapMode, PdnHeatmapOverlay, encode_pdn_heatmap_rgba};
use sparksmith_core::layout::autoroute::wavefront::{
    CpuWavefrontBackend, WavefrontBackend, WavefrontCongestionMap, WavefrontHotspot,
    WavefrontProblem,
};
use sparksmith_core::layout::dc_drop::{
    CpuPdnGridBackend, DcDropField, DcGridSystem, PDN_RESIDUAL_TOL, PdnGridBackend,
    PdnGridSolution, relative_residual,
};
use sparksmith_core::plan::sample::{
    CpuFlowStepBackend, FlowIntegrationConfig, FlowPlacementProblem, FlowStepBackend, L5FlowModel,
};
use std::sync::Arc;

/// Red-Black SOR iterations executed per GPU readback residual check.
const GPU_SOR_BATCH_ITERS: u32 = 400;
/// Maximum total GPU Red-Black SOR iterations before falling back to CPU PCG.
const GPU_SOR_MAX_ITERS: u32 = 4_000;
/// Default Red-Black SOR relaxation factor for GPU passes.
const GPU_SOR_OMEGA: f32 = 1.75;

fn system_to_pdn_input(system: &DcGridSystem, iterations: u32) -> PdnGridInput {
    PdnGridInput {
        nx: system.nx as u32,
        ny: system.ny as u32,
        dx_mm: system.dx_mm as f32,
        dy_mm: system.dy_mm as f32,
        sheet_resistance_ohm_per_sq: system.sheet_resistance_ohm_per_sq as f32,
        copper_thickness_mm: system.foil_thickness_mm as f32,
        copper_mask: system.mask.clone(),
        dirichlet_mask: system.is_dirichlet.clone(),
        dirichlet_voltage_v: system.dirichlet_v.iter().map(|&v| v as f32).collect(),
        // `DcGridSystem::rhs_a` uses positive injected current at sinks; the SOR
        // kernel subtracts `sink_current_a` from neighbor conductance sums.
        sink_current_a: system.rhs_a.iter().map(|&r| (-r) as f32).collect(),
        iterations,
        omega: GPU_SOR_OMEGA,
    }
}

/// Shared convergence gate for a batched Red-Black SOR solver: runs bounded
/// batches checking true discrete residual against `system`, and falls back to
/// deterministic `CpuPdnGridBackend` (f64 Jacobi-PCG) whenever SOR does not
/// converge within the GPU iteration budget.
fn solve_with_sor_or_cpu_fallback<F>(system: &DcGridSystem, run_sor_batches: F) -> PdnGridSolution
where
    F: FnOnce(
        &PdnGridInput,
        u32,
        u32,
        &mut dyn FnMut(&[f32]) -> bool,
    ) -> Result<(Vec<f32>, usize, bool), String>,
{
    let input = system_to_pdn_input(system, GPU_SOR_BATCH_ITERS);
    let mut v_f64_scratch = vec![0.0_f64; system.nx * system.ny];
    let mut check = |v_f32: &[f32]| -> bool {
        if v_f32.len() != v_f64_scratch.len() {
            return false;
        }
        for (dst, &src) in v_f64_scratch.iter_mut().zip(v_f32.iter()) {
            *dst = f64::from(src);
        }
        let res = relative_residual(system, &v_f64_scratch);
        res.is_finite() && res <= PDN_RESIDUAL_TOL
    };

    if let Ok((voltage_f32, iterations, true)) =
        run_sor_batches(&input, GPU_SOR_BATCH_ITERS, GPU_SOR_MAX_ITERS, &mut check)
    {
        let voltage_v: Vec<f64> = voltage_f32.into_iter().map(f64::from).collect();
        let verified_res = relative_residual(system, &voltage_v);
        if verified_res.is_finite() && verified_res <= PDN_RESIDUAL_TOL {
            return PdnGridSolution {
                voltage_v,
                iterations,
                converged: true,
            };
        }
    }

    CpuPdnGridBackend.solve_grid(system)
}

/// Desktop `wgpu`-accelerated [`PdnGridBackend`] with automatic pure-Rust CPU
/// fallback when no compute adapter is available or the grid exceeds GPU caps.
pub struct GpuPdnGridAdapter {
    ctx: Option<Arc<GpuComputeContext>>,
}

impl GpuPdnGridAdapter {
    pub fn new(ctx: Option<Arc<GpuComputeContext>>) -> Self {
        Self { ctx }
    }
}

impl PdnGridBackend for GpuPdnGridAdapter {
    fn solve_grid(&self, system: &DcGridSystem) -> PdnGridSolution {
        let Some(ref ctx) = self.ctx else {
            return CpuPdnGridBackend.solve_grid(system);
        };
        if system.nx == 0
            || system.ny == 0
            || system.nx as u32 > MAX_PDN_GRID_DIM
            || system.ny as u32 > MAX_PDN_GRID_DIM
        {
            return CpuPdnGridBackend.solve_grid(system);
        }
        let solver = WgpuPdnSolver::new(ctx.as_ref().clone());
        solve_with_sor_or_cpu_fallback(system, |input, batch, max_iters, check| {
            let (out, iters, converged) = solver.solve_batched(input, batch, max_iters, check)?;
            Ok((out.voltage_v, iters, converged))
        })
    }
}

/// Desktop `wgpu`-accelerated [`WavefrontBackend`] with automatic pure-Rust CPU
/// fallback.
pub struct GpuWavefrontAdapter {
    ctx: Option<Arc<GpuComputeContext>>,
}

impl GpuWavefrontAdapter {
    pub fn new(ctx: Option<Arc<GpuComputeContext>>) -> Self {
        Self { ctx }
    }
}

impl WavefrontBackend for GpuWavefrontAdapter {
    fn compute_wavefront_congestion(&self, problem: &WavefrontProblem) -> WavefrontCongestionMap {
        let Some(ref ctx) = self.ctx else {
            return CpuWavefrontBackend.compute_wavefront_congestion(problem);
        };
        let nx = problem.grid_nx.max(1) as u32;
        let ny = problem.grid_ny.max(1) as u32;
        let bw = (problem.board_max_mm[0] - problem.board_min_mm[0]).max(1e-3);
        let bh = (problem.board_max_mm[1] - problem.board_min_mm[1]).max(1e-3);
        let to_gx = |x: f32| -> u32 {
            (((x - problem.board_min_mm[0]) / bw) * (nx as f32))
                .floor()
                .clamp(0.0, (nx - 1) as f32) as u32
        };
        let to_gy = |y: f32| -> u32 {
            (((y - problem.board_min_mm[1]) / bh) * (ny as f32))
                .floor()
                .clamp(0.0, (ny - 1) as f32) as u32
        };

        let nets: Vec<WavefrontNet> = problem
            .nets
            .iter()
            .map(|n| WavefrontNet {
                src_x: to_gx(n.start[0]),
                src_y: to_gy(n.start[1]),
                src_layer: 0,
                dst_x: to_gx(n.end[0]),
                dst_y: to_gy(n.end[1]),
                dst_layer: 0,
                corridor_half_width: 1,
                weight: n.weight.max(0.1),
            })
            .collect();
        let input = WavefrontGridInput {
            nx,
            ny,
            num_layers: 1,
            cell_capacity: vec![4.0_f32; (nx * ny) as usize],
            nets,
        };
        let engine = WgpuWavefrontEngine::new(ctx.as_ref().clone());
        let Ok(out) = engine.run(&input) else {
            return CpuWavefrontBackend.compute_wavefront_congestion(problem);
        };

        let mut portal_scores: Vec<Vec<f64>> = problem
            .portal_counts
            .iter()
            .map(|&n| vec![0.0_f64; n])
            .collect();
        let mut hotspots = Vec::new();
        for p in &problem.portals {
            if p.is_constraint {
                continue;
            }
            let mid_x = 0.5 * (p.a[0] + p.b[0]);
            let mid_y = 0.5 * (p.a[1] + p.b[1]);
            let gx = to_gx(mid_x) as usize;
            let gy = to_gy(mid_y) as usize;
            let idx = gy * (nx as usize) + gx;
            let cong = f64::from(out.congestion.get(idx).copied().unwrap_or(0.0));
            let prior = (f64::from(out.routing_cost.get(idx).copied().unwrap_or(0.0)) * 0.25)
                .clamp(0.0, 8.0);
            let li = p.layer_idx as usize;
            if let Some(slot) = portal_scores
                .get_mut(li)
                .and_then(|v| v.get_mut(p.portal_id as usize))
            {
                *slot = prior;
            }
            if cong >= 0.75 {
                hotspots.push(WavefrontHotspot {
                    layer_idx: li,
                    portal_id: p.portal_id,
                    midpoint: [f64::from(mid_x), f64::from(mid_y)],
                    congestion_ratio: cong,
                    prior_penalty: prior,
                });
            }
        }
        hotspots.sort_by(|a, b| {
            b.congestion_ratio
                .total_cmp(&a.congestion_ratio)
                .then(a.layer_idx.cmp(&b.layer_idx))
                .then(a.portal_id.cmp(&b.portal_id))
        });
        hotspots.truncate(64);
        let max_cell_demand = out.demand.iter().copied().fold(0.0_f32, f32::max);

        WavefrontCongestionMap {
            grid_nx: nx as usize,
            grid_ny: ny as usize,
            cell_demand: out.demand,
            portal_scores,
            max_cell_demand,
            hotspots,
        }
    }
}

/// Desktop [`FlowStepBackend`] delegating to the floorplan-exact pure-Rust
/// integrator while exposing the active [`GpuComputeContext`] for batch GPU
/// rollouts.
pub struct GpuFlowStepAdapter {
    ctx: std::sync::OnceLock<Option<Arc<GpuComputeContext>>>,
    eager: bool,
}

impl GpuFlowStepAdapter {
    pub fn new(ctx: Option<Arc<GpuComputeContext>>) -> Self {
        let cell = std::sync::OnceLock::new();
        let _ = cell.set(ctx);
        Self {
            ctx: cell,
            eager: true,
        }
    }

    /// Lazily probes the local `wgpu` compute device on first placement rollout
    /// (zero startup cost, deterministic CPU fallback when headless or GPU-less).
    pub fn lazy() -> Self {
        Self {
            ctx: std::sync::OnceLock::new(),
            eager: false,
        }
    }

    fn context(&self) -> Option<&Arc<GpuComputeContext>> {
        self.ctx
            .get_or_init(|| {
                if self.eager || cfg!(test) {
                    None
                } else {
                    GpuComputeContext::try_headless().map(Arc::new)
                }
            })
            .as_ref()
    }
}

impl FlowStepBackend for GpuFlowStepAdapter {
    fn integrate_flow(
        &self,
        problem: &FlowPlacementProblem,
        initial_positions: &[[f32; 2]],
        config: &FlowIntegrationConfig,
        model: Option<&L5FlowModel>,
    ) -> Vec<[f32; 2]> {
        let _ = self.context();
        // Preserves exact floorplan corridor keepouts, area anchors, and 0-nm
        // locked-anchor invariants across all regimes.
        CpuFlowStepBackend.integrate_flow(problem, initial_positions, config, model)
    }
}

/// Convert a solved [`DcDropField`] from `sparksmith-core` into a zero-rebuild
/// 3D [`PdnHeatmapOverlay`] ready for `Viewport::set_pdn_heatmap`.
pub fn dc_drop_field_to_heatmap_overlay(
    field: &DcDropField,
    mode: PdnHeatmapMode,
    layer_z_min: f32,
    layer_z_max: f32,
    opacity: f32,
) -> PdnHeatmapOverlay {
    let min_mm = field.bounds_nm[0].to_mm_f64();
    let max_mm = field.bounds_nm[1].to_mm_f64();
    let nx = field.nx.max(1) as u32;
    let ny = field.ny.max(1) as u32;
    let (values, min_val, max_val) = match mode {
        PdnHeatmapMode::VoltageDrop => {
            // `dc_drop` solves with sources pinned at `v_min` (0 V) and loads at
            // `v_max`, so `v - v_min` is the positive IR voltage drop magnitude
            // (0 drop at source, maximum drop at load).
            let drops: Vec<f32> = field
                .voltage_v
                .iter()
                .map(|&v| (v - field.v_min).max(0.0))
                .collect();
            let max_drop = (field.v_max - field.v_min).max(1e-6);
            (drops, 0.0, max_drop)
        }
        PdnHeatmapMode::CurrentDensity => (
            field.current_density_a_per_mm2.clone(),
            0.0,
            field.j_max.max(1e-6),
        ),
    };
    let rgba_lut_pixels =
        encode_pdn_heatmap_rgba(&values, &field.mask, nx, ny, min_val, max_val, mode);
    PdnHeatmapOverlay {
        bounds_mm: [
            min_mm[0] as f32,
            min_mm[1] as f32,
            max_mm[0] as f32,
            max_mm[1] as f32,
        ],
        nx,
        ny,
        layer_z_min,
        layer_z_max,
        opacity: opacity.clamp(0.0, 1.0),
        mode,
        rgba_lut_pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu_compute::pdn_pcg::solve_pdn_cpu_batched;
    use sparksmith_core::units::{Nm, PointNm};

    fn analytic_96x8_system() -> DcGridSystem {
        let nx = 96usize;
        let ny = 8usize;
        let total = nx * ny;
        let r_sq = 0.0005_f64;
        let g = 1.0 / r_sq;
        let mut is_dirichlet = vec![0u8; total];
        let mut rhs_a = vec![0.0_f64; total];
        let mut source_cells = Vec::new();
        let mut sink_cells = Vec::new();
        for row in 0..ny {
            let src = row * nx;
            let snk = row * nx + (nx - 1);
            is_dirichlet[src] = 1;
            rhs_a[snk] = 1.0 / (ny as f64);
            source_cells.push(src);
            sink_cells.push(snk);
        }
        let mut diag_g = vec![0.0_f64; total];
        for iy in 0..ny {
            for ix in 0..nx {
                let mut deg = 0.0;
                if ix > 0 {
                    deg += g;
                }
                if ix + 1 < nx {
                    deg += g;
                }
                if iy > 0 {
                    deg += g;
                }
                if iy + 1 < ny {
                    deg += g;
                }
                diag_g[iy * nx + ix] = deg;
            }
        }
        DcGridSystem {
            bounds_mm: [[0.0, 0.0], [nx as f64, ny as f64]],
            bounds_nm: [
                PointNm::new(Nm::ZERO, Nm::ZERO),
                PointNm::new(
                    Nm::from_mm_f64_rounded(nx as f64).unwrap_or(Nm::ZERO),
                    Nm::from_mm_f64_rounded(ny as f64).unwrap_or(Nm::ZERO),
                ),
            ],
            nx,
            ny,
            dx_mm: 1.0,
            dy_mm: 1.0,
            gx_s: g,
            gy_s: g,
            foil_thickness_mm: 0.035,
            sheet_resistance_ohm_per_sq: r_sq,
            mask: vec![1u8; total],
            is_dirichlet,
            dirichlet_v: vec![0.0; total],
            diag_g,
            rhs_a,
            source_cells,
            sink_cells,
            total_copper_cells: total,
            applied_current_a: 1.0,
            resolved_source_indices: vec![0],
            resolved_sink_indices: vec![0],
            unresolved_loads: Vec::new(),
        }
    }

    /// C1 regression: on the 96x8 uniform sheet (`R_sq = 0.5 mΩ/sq`, `1 A`,
    /// exact `5.9375 mV`), 400 SOR iterations alone is far from converged
    /// (`~2.708 mV`) and MUST fail the residual check and fall back to CPU PCG,
    /// converging to within `< 1%` of `5.9375 mV` with `converged == true`.
    #[test]
    fn c1_sor_residual_gate_rejects_unconverged_400_iters_and_falls_back_to_pcg()
    -> Result<(), String> {
        let system = analytic_96x8_system();
        let exact_mv = 5.9375_f64;

        // Raw 400 SOR iterations has huge residual and must NOT pass the gate.
        let raw_input = system_to_pdn_input(&system, 400);
        let (raw_out, _, _) = solve_pdn_cpu_batched(&raw_input, 400, 400, |_| false)?;
        let raw_v_f64: Vec<f64> = raw_out.voltage_v.iter().map(|&v| f64::from(v)).collect();
        let raw_res = relative_residual(&system, &raw_v_f64);
        assert!(
            raw_res > PDN_RESIDUAL_TOL,
            "400 SOR iters must fail residual check (got {raw_res:.3e})"
        );

        // Batched SOR + CPU PCG fallback converges accurately within < 1%.
        let sol = solve_with_sor_or_cpu_fallback(&system, |input, batch, max_iters, check| {
            let (out, iters, converged) = solve_pdn_cpu_batched(input, batch, max_iters, check)?;
            Ok((out.voltage_v, iters, converged))
        });
        assert!(sol.converged, "fallback solve must converge");
        let res = relative_residual(&system, &sol.voltage_v);
        assert!(
            res <= PDN_RESIDUAL_TOL,
            "verified residual {res:.3e} must be <= {PDN_RESIDUAL_TOL:.3e}"
        );
        let max_mv = sol.voltage_v.iter().copied().fold(0.0_f64, f64::max) * 1000.0;
        let rel_err = (max_mv - exact_mv).abs() / exact_mv;
        assert!(
            rel_err < 0.01,
            "96x8 drop {max_mv:.6} mV vs exact {exact_mv:.6} mV (rel_err={rel_err:.4})"
        );

        // Adapter with CPU-only fallback also matches within < 1%.
        let adapter = GpuPdnGridAdapter::new(None);
        let adapter_sol = adapter.solve_grid(&system);
        assert!(adapter_sol.converged);
        let adapter_mv = adapter_sol
            .voltage_v
            .iter()
            .copied()
            .fold(0.0_f64, f64::max)
            * 1000.0;
        assert!((adapter_mv - exact_mv).abs() / exact_mv < 0.01);
        Ok(())
    }

    #[test]
    fn sipi1_voltage_drop_heatmap_is_zero_at_source_and_max_at_load() {
        use crate::pcb_renderer::heatmap::magma_rgb;

        let system = analytic_96x8_system();
        let sol = GpuPdnGridAdapter::new(None).solve_grid(&system);
        assert!(sol.converged);

        let voltage_v: Vec<f32> = sol.voltage_v.iter().map(|&v| v as f32).collect();
        let v_min = voltage_v.iter().copied().fold(f32::INFINITY, f32::min);
        let v_max = voltage_v.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        assert!(
            v_max > v_min + 1e-4,
            "expected positive IR drop along trace"
        );

        let field = DcDropField {
            bounds_nm: system.bounds_nm,
            nx: system.nx,
            ny: system.ny,
            voltage_v,
            current_density_a_per_mm2: vec![0.0; system.nx * system.ny],
            mask: system.mask.clone(),
            v_min,
            v_max,
            j_max: 0.0,
        };

        let overlay =
            dc_drop_field_to_heatmap_overlay(&field, PdnHeatmapMode::VoltageDrop, 0.0, 0.035, 0.8);
        let pixel_at = |ix: usize, iy: usize| -> [u8; 4] {
            let base = (iy * system.nx + ix) * 4;
            [
                overlay.rgba_lut_pixels[base],
                overlay.rgba_lut_pixels[base + 1],
                overlay.rgba_lut_pixels[base + 2],
                overlay.rgba_lut_pixels[base + 3],
            ]
        };

        // Source is at ix = 0 (v == 0, zero drop -> darkest Magma stop).
        let src_px = pixel_at(0, 0);
        let min_rgb = magma_rgb(0.0);
        assert_eq!(src_px, [min_rgb[0], min_rgb[1], min_rgb[2], 255]);

        // Load is at ix = nx - 1 (v == v_max, max drop -> brightest Magma stop).
        let load_px = pixel_at(system.nx - 1, 0);
        let max_rgb = magma_rgb(1.0);
        assert_eq!(load_px, [max_rgb[0], max_rgb[1], max_rgb[2], 255]);

        // Luminance increases monotonically from source to load.
        let luma = |px: [u8; 4]| {
            0.2126 * f32::from(px[0]) + 0.7152 * f32::from(px[1]) + 0.0722 * f32::from(px[2])
        };
        assert!(
            luma(load_px) > luma(src_px) + 200.0,
            "load ({load_px:?}) must be brighter than source ({src_px:?})"
        );
        let mid_px = pixel_at(system.nx / 2, 0);
        assert!(luma(src_px) < luma(mid_px) && luma(mid_px) < luma(load_px));
    }
}
