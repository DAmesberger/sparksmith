//! Fine-grid (`<= 512×512`) GPU PDN IR-drop & current-density solver
//! (`WgpuPdnSolver`) with exact pure-Rust CPU reference evaluator.
//!
//! Solves the 2D masked Poisson/Laplacian equation over copper regions with
//! Dirichlet voltage sources and sink current loads using race-free Red-Black
//! damped-SOR (reduces to Gauss-Seidel at `omega = 1.0`) on a
//! `@workgroup_size(16, 16)` WGSL compute shader, then evaluates the
//! volumetric current density `J = |∇V| / (R_sheet * t_copper)` in `A/mm²`.

use super::{GpuComputeContext, bytes_to_f32_vec, f32_slice_to_bytes};
use egui_wgpu::wgpu;

/// Maximum grid dimension per axis supported by [`WgpuPdnSolver`].
pub const MAX_PDN_GRID_DIM: u32 = 512;

/// Inline WGSL compute shader for Red-Black damped-SOR Laplacian solve and
/// current-density evaluation (`@workgroup_size(16, 16)`).
pub const PDN_SOLVER_WGSL: &str = r#"
struct PdnParams {
    nx: u32,
    ny: u32,
    parity: u32,       // 0 = red cells ((x+y)&1 == 0), 1 = black cells ((x+y)&1 == 1)
    _pad0: u32,
    gx: f32,           // (dy / dx) / R_sheet
    gy: f32,           // (dx / dy) / R_sheet
    omega: f32,        // SOR relaxation factor in (0, 1.95]
    inv_r_t: f32,      // 1.0 / (R_sheet * copper_thickness_mm)
    inv_dx: f32,       // 1.0 / dx_mm
    inv_dy: f32,       // 1.0 / dy_mm
    _pad1: f32,
    _pad2: f32,
};

@group(0) @binding(0) var<uniform> params: PdnParams;
// cell_info[idx] = (copper_flag, dirichlet_flag, dirichlet_voltage_v, sink_current_a)
@group(0) @binding(1) var<storage, read> cell_info: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> voltage: array<f32>;
@group(0) @binding(3) var<storage, read_write> current_density: array<f32>;

@compute @workgroup_size(16, 16)
fn sor_step(@builtin(global_invocation_id) gid: vec3<u32>) {
    let x = gid.x;
    let y = gid.y;
    if (x >= params.nx || y >= params.ny) {
        return;
    }
    if (((x + y) & 1u) != params.parity) {
        return;
    }
    let idx = y * params.nx + x;
    let info = cell_info[idx];
    if (info.x < 0.5) {
        voltage[idx] = 0.0;
        return;
    }
    if (info.y > 0.5) {
        voltage[idx] = info.z;
        return;
    }

    var g_sum = 0.0;
    var gv_sum = 0.0;

    if (x > 0u) {
        let ni = idx - 1u;
        if (cell_info[ni].x > 0.5) {
            g_sum = g_sum + params.gx;
            gv_sum = gv_sum + params.gx * voltage[ni];
        }
    }
    if (x + 1u < params.nx) {
        let ni = idx + 1u;
        if (cell_info[ni].x > 0.5) {
            g_sum = g_sum + params.gx;
            gv_sum = gv_sum + params.gx * voltage[ni];
        }
    }
    if (y > 0u) {
        let ni = idx - params.nx;
        if (cell_info[ni].x > 0.5) {
            g_sum = g_sum + params.gy;
            gv_sum = gv_sum + params.gy * voltage[ni];
        }
    }
    if (y + 1u < params.ny) {
        let ni = idx + params.nx;
        if (cell_info[ni].x > 0.5) {
            g_sum = g_sum + params.gy;
            gv_sum = gv_sum + params.gy * voltage[ni];
        }
    }

    if (g_sum > 1e-12) {
        let v_gs = (gv_sum - info.w) / g_sum;
        let v_old = voltage[idx];
        voltage[idx] = v_old + params.omega * (v_gs - v_old);
    }
}

@compute @workgroup_size(16, 16)
fn compute_current_density(@builtin(global_invocation_id) gid: vec3<u32>) {
    let x = gid.x;
    let y = gid.y;
    if (x >= params.nx || y >= params.ny) {
        return;
    }
    let idx = y * params.nx + x;
    let info = cell_info[idx];
    if (info.x < 0.5) {
        current_density[idx] = 0.0;
        return;
    }

    let v_c = voltage[idx];
    let has_l = (x > 0u) && (cell_info[idx - 1u].x > 0.5);
    let has_r = (x + 1u < params.nx) && (cell_info[idx + 1u].x > 0.5);
    let has_d = (y > 0u) && (cell_info[idx - params.nx].x > 0.5);
    let has_u = (y + 1u < params.ny) && (cell_info[idx + params.nx].x > 0.5);

    var dv_dx = 0.0;
    if (has_l && has_r) {
        dv_dx = 0.5 * (voltage[idx + 1u] - voltage[idx - 1u]) * params.inv_dx;
    } else if (has_r) {
        dv_dx = (voltage[idx + 1u] - v_c) * params.inv_dx;
    } else if (has_l) {
        dv_dx = (v_c - voltage[idx - 1u]) * params.inv_dx;
    }

    var dv_dy = 0.0;
    if (has_d && has_u) {
        dv_dy = 0.5 * (voltage[idx + params.nx] - voltage[idx - params.nx]) * params.inv_dy;
    } else if (has_u) {
        dv_dy = (voltage[idx + params.nx] - v_c) * params.inv_dy;
    } else if (has_d) {
        dv_dy = (v_c - voltage[idx - params.nx]) * params.inv_dy;
    }

    let e_mag = sqrt(dv_dx * dv_dx + dv_dy * dv_dy);
    current_density[idx] = e_mag * params.inv_r_t;
}
"#;

/// Self-contained fine-grid PDN IR-drop problem input matching B2's shape.
#[derive(Clone, Debug)]
pub struct PdnGridInput {
    pub nx: u32,
    pub ny: u32,
    pub dx_mm: f32,
    pub dy_mm: f32,
    /// Sheet resistance in Ohm/square (e.g. `0.0005` for 1 oz Cu).
    pub sheet_resistance_ohm_per_sq: f32,
    /// Copper foil thickness in mm (e.g. `0.035` for 1 oz Cu).
    pub copper_thickness_mm: f32,
    /// Per-cell copper mask (`nx * ny`; `0` = void, non-zero = copper).
    pub copper_mask: Vec<u8>,
    /// Per-cell Dirichlet voltage source mask (`nx * ny`; non-zero = fixed).
    pub dirichlet_mask: Vec<u8>,
    /// Per-cell voltage (V): enforced at Dirichlet nodes and initial guess elsewhere.
    pub dirichlet_voltage_v: Vec<f32>,
    /// Per-cell current sink drawn in Amperes (positive drains current).
    pub sink_current_a: Vec<f32>,
    /// Number of Red-Black SOR iterations.
    pub iterations: u32,
    /// Relaxation factor `omega` in `(0.0, 1.95]` (typically `1.5..=1.85`).
    pub omega: f32,
}

/// Solved 2D PDN voltage & current-density field.
#[derive(Clone, Debug)]
pub struct PdnFieldOutput {
    pub nx: u32,
    pub ny: u32,
    /// Per-cell solved voltage in Volts (`nx * ny`).
    pub voltage_v: Vec<f32>,
    /// Per-cell volumetric current density in `A/mm²` (`nx * ny`).
    pub current_density_a_per_mm2: Vec<f32>,
    /// Minimum voltage over copper cells.
    pub min_voltage_v: f32,
    /// Maximum voltage over copper cells.
    pub max_voltage_v: f32,
    /// Maximum voltage drop (`max_voltage_v - min_voltage_v`) over copper cells.
    pub max_drop_v: f32,
    /// Peak current density in `A/mm²` over copper cells.
    pub max_current_density_a_per_mm2: f32,
    /// Whether this solve executed on the GPU compute pipeline.
    pub used_gpu: bool,
}

fn validate_pdn_input(input: &PdnGridInput) -> Result<(), String> {
    if input.nx == 0 || input.ny == 0 {
        return Err("PDN grid dimensions must be positive".to_owned());
    }
    if input.nx > MAX_PDN_GRID_DIM || input.ny > MAX_PDN_GRID_DIM {
        return Err("PDN grid dimensions exceed maximum 512x512".to_owned());
    }
    let count = (input.nx as usize) * (input.ny as usize);
    if input.copper_mask.len() != count
        || input.dirichlet_mask.len() != count
        || input.dirichlet_voltage_v.len() != count
        || input.sink_current_a.len() != count
    {
        return Err("PDN grid arrays must all have length nx * ny".to_owned());
    }
    if !(input.dx_mm > 0.0
        && input.dy_mm > 0.0
        && input.sheet_resistance_ohm_per_sq > 0.0
        && input.copper_thickness_mm > 0.0)
    {
        return Err(
            "PDN pitch, sheet resistance, and copper thickness must be positive".to_owned(),
        );
    }
    Ok(())
}

fn summarize_field(
    input: &PdnGridInput,
    voltage_v: Vec<f32>,
    current_density_a_per_mm2: Vec<f32>,
    used_gpu: bool,
) -> PdnFieldOutput {
    let mut min_v = f32::INFINITY;
    let mut max_v = f32::NEG_INFINITY;
    let mut max_j = 0.0_f32;
    for (idx, &mask) in input.copper_mask.iter().enumerate() {
        if mask == 0 {
            continue;
        }
        let v = voltage_v[idx];
        let j = current_density_a_per_mm2[idx];
        min_v = min_v.min(v);
        max_v = max_v.max(v);
        max_j = max_j.max(j);
    }
    if !min_v.is_finite() {
        min_v = 0.0;
        max_v = 0.0;
    }
    PdnFieldOutput {
        nx: input.nx,
        ny: input.ny,
        voltage_v,
        current_density_a_per_mm2,
        min_voltage_v: min_v,
        max_voltage_v: max_v,
        max_drop_v: (max_v - min_v).max(0.0),
        max_current_density_a_per_mm2: max_j,
        used_gpu,
    }
}

/// Reference voltage offset for f32 SOR solves: subtracting a constant anchor
/// from all Dirichlet nodes removes catastrophic cancellation in `∇V` when the
/// rail sits at a large DC offset (e.g. `3.3 V` or `12.0 V`) while solving the
/// exact same linear system `∇·(G ∇u) = -I` (`u = V - v_anchor`).
fn dirichlet_voltage_anchor(input: &PdnGridInput) -> f32 {
    for (idx, (&cu, &dir)) in input
        .copper_mask
        .iter()
        .zip(input.dirichlet_mask.iter())
        .enumerate()
    {
        if cu != 0 && dir != 0 {
            let v = input.dirichlet_voltage_v[idx];
            if v.is_finite() {
                return v;
            }
        }
    }
    0.0
}

/// Run Red-Black damped-SOR on CPU in bounded batches of `batch_iters` up to
/// `max_iters`, calling `check_converged(&voltage)` after each batch and
/// returning `(output, total_iters, converged)`.
pub fn solve_pdn_cpu_batched<F>(
    input: &PdnGridInput,
    batch_iters: u32,
    max_iters: u32,
    mut check_converged: F,
) -> Result<(PdnFieldOutput, usize, bool), String>
where
    F: FnMut(&[f32]) -> bool,
{
    validate_pdn_input(input)?;
    let nx = input.nx as usize;
    let ny = input.ny as usize;
    let count = nx * ny;
    let gx = (input.dy_mm / input.dx_mm) / input.sheet_resistance_ohm_per_sq;
    let gy = (input.dx_mm / input.dy_mm) / input.sheet_resistance_ohm_per_sq;
    let omega = input.omega.clamp(0.1, 1.95);
    let inv_dx = 1.0 / input.dx_mm;
    let inv_dy = 1.0 / input.dy_mm;
    let inv_r_t = 1.0 / (input.sheet_resistance_ohm_per_sq * input.copper_thickness_mm);
    let v_anchor = dirichlet_voltage_anchor(input);

    let mut voltage = vec![0.0_f32; count];
    for (idx, dst) in voltage.iter_mut().enumerate().take(count) {
        if input.copper_mask[idx] != 0 {
            *dst = input.dirichlet_voltage_v[idx] - v_anchor;
        }
    }

    let step = batch_iters.max(1);
    let budget = max_iters.max(step);
    let mut total_iters = 0u32;
    let mut converged = false;

    while total_iters < budget {
        let run_now = step.min(budget - total_iters);
        for _ in 0..run_now {
            for parity in 0..2usize {
                for y in 0..ny {
                    for x in 0..nx {
                        if ((x + y) & 1) != parity {
                            continue;
                        }
                        let idx = y * nx + x;
                        if input.copper_mask[idx] == 0 {
                            voltage[idx] = 0.0;
                            continue;
                        }
                        if input.dirichlet_mask[idx] != 0 {
                            voltage[idx] = input.dirichlet_voltage_v[idx] - v_anchor;
                            continue;
                        }
                        let mut g_sum = 0.0_f32;
                        let mut gv_sum = 0.0_f32;
                        if x > 0 && input.copper_mask[idx - 1] != 0 {
                            g_sum += gx;
                            gv_sum += gx * voltage[idx - 1];
                        }
                        if x + 1 < nx && input.copper_mask[idx + 1] != 0 {
                            g_sum += gx;
                            gv_sum += gx * voltage[idx + 1];
                        }
                        if y > 0 && input.copper_mask[idx - nx] != 0 {
                            g_sum += gy;
                            gv_sum += gy * voltage[idx - nx];
                        }
                        if y + 1 < ny && input.copper_mask[idx + nx] != 0 {
                            g_sum += gy;
                            gv_sum += gy * voltage[idx + nx];
                        }
                        if g_sum > 1e-12 {
                            let v_gs = (gv_sum - input.sink_current_a[idx]) / g_sum;
                            let v_old = voltage[idx];
                            voltage[idx] = v_old + omega * (v_gs - v_old);
                        }
                    }
                }
            }
        }
        total_iters += run_now;
        let is_conv = if v_anchor == 0.0 {
            check_converged(&voltage)
        } else {
            let shifted: Vec<f32> = voltage
                .iter()
                .enumerate()
                .map(|(i, &u)| {
                    if input.copper_mask[i] != 0 {
                        u + v_anchor
                    } else {
                        0.0
                    }
                })
                .collect();
            check_converged(&shifted)
        };
        if is_conv {
            converged = true;
            break;
        }
    }

    let mut current_density = vec![0.0_f32; count];
    for y in 0..ny {
        for x in 0..nx {
            let idx = y * nx + x;
            if input.copper_mask[idx] == 0 {
                continue;
            }
            let v_c = voltage[idx];
            let has_l = x > 0 && input.copper_mask[idx - 1] != 0;
            let has_r = x + 1 < nx && input.copper_mask[idx + 1] != 0;
            let has_d = y > 0 && input.copper_mask[idx - nx] != 0;
            let has_u = y + 1 < ny && input.copper_mask[idx + nx] != 0;

            let dv_dx = if has_l && has_r {
                0.5 * (voltage[idx + 1] - voltage[idx - 1]) * inv_dx
            } else if has_r {
                (voltage[idx + 1] - v_c) * inv_dx
            } else if has_l {
                (v_c - voltage[idx - 1]) * inv_dx
            } else {
                0.0
            };

            let dv_dy = if has_d && has_u {
                0.5 * (voltage[idx + nx] - voltage[idx - nx]) * inv_dy
            } else if has_u {
                (voltage[idx + nx] - v_c) * inv_dy
            } else if has_d {
                (v_c - voltage[idx - nx]) * inv_dy
            } else {
                0.0
            };

            current_density[idx] = (dv_dx * dv_dx + dv_dy * dv_dy).sqrt() * inv_r_t;
        }
    }

    if v_anchor != 0.0 {
        for (idx, v) in voltage.iter_mut().enumerate().take(count) {
            if input.copper_mask[idx] != 0 {
                *v += v_anchor;
            }
        }
    }

    Ok((
        summarize_field(input, voltage, current_density, false),
        total_iters as usize,
        converged,
    ))
}

/// Exact pure-Rust CPU reference evaluator for Red-Black damped-SOR PDN IR drop.
pub fn solve_pdn_cpu(input: &PdnGridInput) -> Result<PdnFieldOutput, String> {
    let iters = input.iterations.max(1);
    let (out, _, _) = solve_pdn_cpu_batched(input, iters, iters, |_| false)?;
    Ok(out)
}

/// `wgpu` fine-grid PDN solver.
pub struct WgpuPdnSolver {
    ctx: GpuComputeContext,
    bind_group_layout: wgpu::BindGroupLayout,
    sor_pipeline: wgpu::ComputePipeline,
    current_pipeline: wgpu::ComputePipeline,
}

impl WgpuPdnSolver {
    /// Compile the `PDN_SOLVER_WGSL` compute pipelines on `ctx`.
    pub fn new(ctx: GpuComputeContext) -> Self {
        let module = ctx
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("sparksmith_pdn_solver_wgsl"),
                source: wgpu::ShaderSource::Wgsl(PDN_SOLVER_WGSL.into()),
            });

        let bind_group_layout =
            ctx.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("sparksmith_pdn_solver_bgl"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: std::num::NonZeroU64::new(48),
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: false },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 3,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: false },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                    ],
                });

        let pipeline_layout = ctx
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("sparksmith_pdn_solver_pl"),
                bind_group_layouts: &[Some(&bind_group_layout)],
                immediate_size: 0,
            });

        let sor_pipeline = ctx
            .device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("sparksmith_pdn_sor_pipeline"),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some("sor_step"),
                compilation_options: Default::default(),
                cache: None,
            });

        let current_pipeline =
            ctx.device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("sparksmith_pdn_current_pipeline"),
                    layout: Some(&pipeline_layout),
                    module: &module,
                    entry_point: Some("compute_current_density"),
                    compilation_options: Default::default(),
                    cache: None,
                });

        Self {
            ctx,
            bind_group_layout,
            sor_pipeline,
            current_pipeline,
        }
    }

    /// Solve the PDN voltage and current-density fields on the GPU for a fixed
    /// iteration count (`input.iterations`).
    pub fn solve(&self, input: &PdnGridInput) -> Result<PdnFieldOutput, String> {
        let iters = input.iterations.max(1);
        let (out, _, _) = self.solve_batched(input, iters, iters, |_| false)?;
        Ok(out)
    }

    /// Solve the PDN voltage and current-density fields on the GPU in bounded
    /// SOR batches of `batch_iters` up to `max_iters`, reading back nodal
    /// voltages after each batch and stopping as soon as `check_converged`
    /// verifies the discrete conductance residual.
    pub fn solve_batched<F>(
        &self,
        input: &PdnGridInput,
        batch_iters: u32,
        max_iters: u32,
        mut check_converged: F,
    ) -> Result<(PdnFieldOutput, usize, bool), String>
    where
        F: FnMut(&[f32]) -> bool,
    {
        validate_pdn_input(input)?;
        let count = (input.nx as usize) * (input.ny as usize);
        let gx = (input.dy_mm / input.dx_mm) / input.sheet_resistance_ohm_per_sq;
        let gy = (input.dx_mm / input.dy_mm) / input.sheet_resistance_ohm_per_sq;
        let omega = input.omega.clamp(0.1, 1.95);
        let inv_dx = 1.0 / input.dx_mm;
        let inv_dy = 1.0 / input.dy_mm;
        let inv_r_t = 1.0 / (input.sheet_resistance_ohm_per_sq * input.copper_thickness_mm);
        let v_anchor = dirichlet_voltage_anchor(input);

        let mut cell_info = Vec::with_capacity(count * 4);
        let mut init_v = Vec::with_capacity(count);
        for idx in 0..count {
            let cu = if input.copper_mask[idx] != 0 {
                1.0
            } else {
                0.0
            };
            let dir = if input.dirichlet_mask[idx] != 0 {
                1.0
            } else {
                0.0
            };
            let v_shifted = input.dirichlet_voltage_v[idx] - v_anchor;
            let v0 = if input.copper_mask[idx] != 0 {
                v_shifted
            } else {
                0.0
            };
            cell_info.extend_from_slice(&[cu, dir, v_shifted, input.sink_current_a[idx]]);
            init_v.push(v0);
        }

        let make_params = |parity: u32| -> [u8; 48] {
            let words: [u32; 12] = [
                input.nx,
                input.ny,
                parity,
                0,
                gx.to_bits(),
                gy.to_bits(),
                omega.to_bits(),
                inv_r_t.to_bits(),
                inv_dx.to_bits(),
                inv_dy.to_bits(),
                0,
                0,
            ];
            let mut bytes = [0u8; 48];
            for (k, w) in words.iter().enumerate() {
                bytes[k * 4..k * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            bytes
        };

        let params_red = self.ctx.create_buffer_init(
            "pdn_params_red",
            &make_params(0),
            wgpu::BufferUsages::UNIFORM,
        )?;
        let params_black = self.ctx.create_buffer_init(
            "pdn_params_black",
            &make_params(1),
            wgpu::BufferUsages::UNIFORM,
        )?;
        let info_buf = self.ctx.create_buffer_init(
            "pdn_cell_info",
            &f32_slice_to_bytes(&cell_info),
            wgpu::BufferUsages::STORAGE,
        )?;
        let voltage_buf = self.ctx.create_buffer_init(
            "pdn_voltage",
            &f32_slice_to_bytes(&init_v),
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        )?;
        let current_buf = self.ctx.create_buffer_init(
            "pdn_current",
            &vec![0u8; count * 4],
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        )?;

        let make_bg = |label, pbuf: &wgpu::Buffer| {
            self.ctx
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(label),
                    layout: &self.bind_group_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: pbuf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: info_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: voltage_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: current_buf.as_entire_binding(),
                        },
                    ],
                })
        };
        let bg_red = make_bg("pdn_bg_red", &params_red);
        let bg_black = make_bg("pdn_bg_black", &params_black);

        let wg_x = input.nx.div_ceil(16);
        let wg_y = input.ny.div_ceil(16);
        let byte_len = (count * 4) as u64;

        let step = batch_iters.max(1);
        let budget = max_iters.max(step);
        let mut total_iters = 0u32;
        let mut converged = false;
        let mut voltage_v = Vec::new();

        while total_iters < budget {
            let run_now = step.min(budget - total_iters);
            let mut encoder =
                self.ctx
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("sparksmith_pdn_sor_batch"),
                    });
            for _ in 0..run_now {
                {
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("pdn_sor_red"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.sor_pipeline);
                    pass.set_bind_group(0, &bg_red, &[]);
                    pass.dispatch_workgroups(wg_x, wg_y, 1);
                }
                {
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("pdn_sor_black"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.sor_pipeline);
                    pass.set_bind_group(0, &bg_black, &[]);
                    pass.dispatch_workgroups(wg_x, wg_y, 1);
                }
            }
            self.ctx.queue.submit([encoder.finish()]);
            total_iters += run_now;

            let v_bytes = self
                .ctx
                .readback_bytes("pdn_readback_v", &voltage_buf, byte_len)?;
            voltage_v = bytes_to_f32_vec(&v_bytes);
            if v_anchor != 0.0 {
                for (idx, v) in voltage_v.iter_mut().enumerate().take(count) {
                    if input.copper_mask[idx] != 0 {
                        *v += v_anchor;
                    }
                }
            }
            if check_converged(&voltage_v) {
                converged = true;
                break;
            }
        }

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("sparksmith_pdn_current_enc"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("pdn_current_density"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.current_pipeline);
            pass.set_bind_group(0, &bg_red, &[]);
            pass.dispatch_workgroups(wg_x, wg_y, 1);
        }
        self.ctx.queue.submit([encoder.finish()]);

        let j_bytes = self
            .ctx
            .readback_bytes("pdn_readback_j", &current_buf, byte_len)?;
        let current_density = bytes_to_f32_vec(&j_bytes);

        Ok((
            summarize_field(input, voltage_v, current_density, true),
            total_iters as usize,
            converged,
        ))
    }
}

/// Solve PDN IR drop on GPU when `ctx` is `Some`, falling back transparently
/// to the CPU reference solver when unavailable.
pub fn solve_pdn_with_fallback(
    ctx: Option<&GpuComputeContext>,
    input: &PdnGridInput,
) -> Result<PdnFieldOutput, String> {
    if let Some(ctx) = ctx {
        let solver = WgpuPdnSolver::new(ctx.clone());
        if let Ok(out) = solver.solve(input) {
            return Ok(out);
        }
    }
    solve_pdn_cpu(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 64x32 copper plane with an etched slot cutout, 3.3V source on left edge,
    /// and a 2.0 A load cluster on the right edge.
    fn sample_pdn_grid() -> PdnGridInput {
        let nx = 64u32;
        let ny = 32u32;
        let count = (nx * ny) as usize;
        let mut copper_mask = vec![1u8; count];
        let mut dirichlet_mask = vec![0u8; count];
        let dirichlet_voltage_v = vec![3.3_f32; count];
        let mut sink_current_a = vec![0.0_f32; count];

        // Void border & central slot forcing current around a neck.
        for y in 0..ny {
            for x in 0..nx {
                let idx = (y * nx + x) as usize;
                if y == 0 || y == ny - 1 {
                    copper_mask[idx] = 0;
                    continue;
                }
                if (28..=34).contains(&x) && (6..=25).contains(&y) {
                    copper_mask[idx] = 0;
                    continue;
                }
                if x <= 1 && y >= 4 && y <= ny - 5 {
                    dirichlet_mask[idx] = 1;
                }
                if x >= nx - 4 && x <= nx - 2 && (12..=19).contains(&y) {
                    sink_current_a[idx] = 2.0 / 24.0;
                }
            }
        }

        PdnGridInput {
            nx,
            ny,
            dx_mm: 0.5,
            dy_mm: 0.5,
            sheet_resistance_ohm_per_sq: 0.0005,
            copper_thickness_mm: 0.035,
            copper_mask,
            dirichlet_mask,
            dirichlet_voltage_v,
            sink_current_a,
            iterations: 240,
            omega: 1.65,
        }
    }

    #[test]
    fn pdn_cpu_models_ir_drop_and_slot_current_crowding() -> Result<(), String> {
        let input = sample_pdn_grid();
        let out = solve_pdn_cpu(&input)?;
        assert!(!out.used_gpu);
        assert!(out.max_drop_v > 0.0005 && out.max_drop_v < 0.2);
        assert!(out.max_current_density_a_per_mm2 > 1.0);
        // Void cells stay zero.
        assert_eq!(out.voltage_v[0], 0.0);
        assert_eq!(out.current_density_a_per_mm2[0], 0.0);
        Ok(())
    }

    #[test]
    fn pdn_gpu_matches_cpu_within_1e3() -> Result<(), String> {
        assert!(PDN_SOLVER_WGSL.contains("@workgroup_size(16, 16)"));
        let Some(ctx) = GpuComputeContext::try_headless() else {
            if std::env::var_os("SPARKSMITH_REQUIRE_GPU").is_some() {
                return Err("SPARKSMITH_REQUIRE_GPU set but no GPU adapter found".to_owned());
            }
            eprintln!("pdn_pcg GPU parity skipped: no compute adapter");
            return Ok(());
        };
        let input = sample_pdn_grid();
        let cpu = solve_pdn_cpu(&input)?;
        let solver = WgpuPdnSolver::new(ctx.clone());
        let gpu = solver.solve(&input)?;
        assert!(gpu.used_gpu);

        let mut max_v_err = 0.0_f32;
        let mut max_j_err = 0.0_f32;
        for i in 0..cpu.voltage_v.len() {
            max_v_err = max_v_err.max((cpu.voltage_v[i] - gpu.voltage_v[i]).abs());
            max_j_err = max_j_err
                .max((cpu.current_density_a_per_mm2[i] - gpu.current_density_a_per_mm2[i]).abs());
        }
        eprintln!(
            "pdn_pcg parity ({}): max_v_err={max_v_err:.3e}, max_j_err={max_j_err:.3e}",
            ctx.backend_name()
        );
        assert!(
            max_v_err < 1e-3,
            "PDN voltage GPU-vs-CPU parity exceeded 1e-3: {max_v_err}"
        );
        assert!(
            max_j_err < 1e-3,
            "PDN current-density GPU-vs-CPU parity exceeded 1e-3: {max_j_err}"
        );
        Ok(())
    }
}
