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
    CpuPdnGridBackend, DcDropField, DcGridSystem, PdnGridBackend, PdnGridSolution,
};
use sparksmith_core::plan::sample::{
    CpuFlowStepBackend, FlowIntegrationConfig, FlowPlacementProblem, FlowStepBackend, L5FlowModel,
};
use std::sync::Arc;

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
        let input = PdnGridInput {
            nx: system.nx as u32,
            ny: system.ny as u32,
            dx_mm: system.dx_mm as f32,
            dy_mm: system.dy_mm as f32,
            sheet_resistance_ohm_per_sq: system.sheet_resistance_ohm_per_sq as f32,
            copper_thickness_mm: system.foil_thickness_mm as f32,
            copper_mask: system.mask.clone(),
            dirichlet_mask: system.is_dirichlet.clone(),
            dirichlet_voltage_v: system.dirichlet_v.iter().map(|&v| v as f32).collect(),
            // `DcGridSystem::rhs_a` uses negative values for current drawn at sinks.
            sink_current_a: system.rhs_a.iter().map(|&r| (-r) as f32).collect(),
            iterations: 400,
            omega: 1.75,
        };
        let solver = WgpuPdnSolver::new(ctx.as_ref().clone());
        match solver.solve(&input) {
            Ok(out) => PdnGridSolution {
                voltage_v: out.voltage_v.into_iter().map(f64::from).collect(),
                iterations: input.iterations as usize,
                converged: true,
            },
            Err(_) => CpuPdnGridBackend.solve_grid(system),
        }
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
        let max_cell_demand = out
            .demand
            .iter()
            .copied()
            .fold(0.0_f32, f32::max);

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
            // Convert voltage relative to source into positive voltage drop magnitude.
            let drops: Vec<f32> = field
                .voltage_v
                .iter()
                .map(|&v| (field.v_max - v).max(0.0))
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
