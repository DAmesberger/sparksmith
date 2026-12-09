//! GPU-accelerated parallel multi-net congestion & Manhattan/corridor density
//! accumulation engine (`WgpuWavefrontEngine`) with exact CPU reference.
//!
//! Dispatches one compute thread per `(x, y, layer)` grid cell on
//! `@workgroup_size(64)` so accumulation is completely atomic-free and
//! deterministic across Metal, Vulkan, DX12, and CPU.

use super::{GpuComputeContext, bytes_to_f32_vec, f32_slice_to_bytes, u32_slice_to_bytes};
use egui_wgpu::wgpu;

/// Inline WGSL compute shader for multi-layer congestion and Manhattan/corridor
/// routing density accumulation (`@workgroup_size(64)`).
pub const WAVEFRONT_WGSL: &str = r#"
struct WavefrontParams {
    nx: u32,
    ny: u32,
    num_layers: u32,
    num_nets: u32,
};

struct WavefrontNetGpu {
    a: vec4<u32>, // (src_x, src_y, src_layer, dst_x)
    b: vec4<u32>, // (dst_y, dst_layer, corridor_half_width, bitcast<u32>(weight))
};

@group(0) @binding(0) var<uniform> params: WavefrontParams;
@group(0) @binding(1) var<storage, read> cell_capacity: array<f32>;
@group(0) @binding(2) var<storage, read> nets: array<WavefrontNetGpu>;
// out_metrics[idx] = (demand, congestion, routing_cost, overflow)
@group(0) @binding(3) var<storage, read_write> out_metrics: array<vec4<f32>>;

@compute @workgroup_size(64)
fn accumulate_congestion(@builtin(global_invocation_id) gid: vec3<u32>) {
    let plane = params.nx * params.ny;
    let total = plane * params.num_layers;
    let idx = gid.x;
    if (idx >= total) {
        return;
    }

    let layer = idx / plane;
    let rem = idx - layer * plane;
    let y = rem / params.nx;
    let x = rem - y * params.nx;

    var demand = 0.0;

    for (var n = 0u; n < params.num_nets; n = n + 1u) {
        let net = nets[n];
        let sx = net.a.x;
        let sy = net.a.y;
        let sl = net.a.z;
        let dx = net.a.w;
        let dy = net.b.x;
        let dl = net.b.y;
        let radius = net.b.z;
        let weight = bitcast<f32>(net.b.w);

        let min_l = min(sl, dl);
        let max_l = max(sl, dl);
        if (layer < min_l || layer > max_l) {
            continue;
        }

        let min_x = min(sx, dx);
        let max_x = max(sx, dx);
        let min_y = min(sy, dy);
        let max_y = max(sy, dy);

        let dist_x = select(0u, min_x - x, x < min_x) + select(0u, x - max_x, x > max_x);
        let dist_y = select(0u, min_y - y, y < min_y) + select(0u, y - max_y, y > max_y);
        let d_box = max(dist_x, dist_y);
        if (d_box > radius) {
            continue;
        }

        let span_l = f32((max_l - min_l) + 1u);
        if (d_box == 0u) {
            let span_x = (max_x - min_x) + 1u;
            let span_y = (max_y - min_y) + 1u;
            let on_hv = (y == sy) || (x == dx);
            let on_vh = (x == sx) || (y == dy);
            let l_prob = (select(0.0, 0.5, on_hv) + select(0.0, 0.5, on_vh));
            let bbox_prob = f32(span_x + span_y - 1u) / f32(span_x * span_y);
            let contrib = (0.5 * l_prob + 0.5 * bbox_prob) / span_l;
            demand = demand + contrib * weight;
        } else {
            let halo = (0.25 / (f32(d_box) + 1.0)) / span_l;
            demand = demand + halo * weight;
        }
    }

    let cap = cell_capacity[idx];
    var congestion = 0.0;
    var overflow = 0.0;
    if (cap <= 1e-6) {
        overflow = demand;
        congestion = select(0.0, 100.0 + demand, demand > 0.0);
    } else {
        overflow = max(demand - cap, 0.0);
        congestion = demand / cap;
    }
    let routing_cost = 1.0 + congestion * congestion;
    out_metrics[idx] = vec4<f32>(demand, congestion, routing_cost, overflow);
}
"#;

/// Single two-terminal net span for wavefront congestion accumulation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WavefrontNet {
    pub src_x: u32,
    pub src_y: u32,
    pub src_layer: u32,
    pub dst_x: u32,
    pub dst_y: u32,
    pub dst_layer: u32,
    pub weight: f32,
    pub corridor_half_width: u32,
}

/// Self-contained multi-layer routing grid congestion input matching B2's shape.
#[derive(Clone, Debug)]
pub struct WavefrontGridInput {
    pub nx: u32,
    pub ny: u32,
    pub num_layers: u32,
    /// Per-cell routing track capacity (`nx * ny * num_layers`; `0.0` = blocked).
    pub cell_capacity: Vec<f32>,
    /// Multi-net spans to accumulate into the congestion map.
    pub nets: Vec<WavefrontNet>,
}

/// Multi-layer congestion & negotiated-routing cost field.
#[derive(Clone, Debug)]
pub struct WavefrontOutput {
    pub nx: u32,
    pub ny: u32,
    pub num_layers: u32,
    /// Probabilistic routing demand per cell (`nx * ny * num_layers`).
    pub demand: Vec<f32>,
    /// Demand / capacity ratio per cell (`nx * ny * num_layers`).
    pub congestion: Vec<f32>,
    /// Negotiated routing cost `1 + congestion^2` per cell (`nx * ny * num_layers`).
    pub routing_cost: Vec<f32>,
    /// Peak congestion ratio across all cells.
    pub max_congestion: f32,
    /// Sum of `max(demand - capacity, 0)` across all cells.
    pub total_overflow: f32,
    /// Whether this accumulation executed on the GPU compute pipeline.
    pub used_gpu: bool,
}

fn validate_wavefront_input(input: &WavefrontGridInput) -> Result<(), String> {
    if input.nx == 0 || input.ny == 0 || input.num_layers == 0 {
        return Err("wavefront grid dimensions and layer count must be positive".to_owned());
    }
    let total = (input.nx as usize) * (input.ny as usize) * (input.num_layers as usize);
    if input.cell_capacity.len() != total {
        return Err("cell_capacity length must equal nx * ny * num_layers".to_owned());
    }
    Ok(())
}

/// Exact pure-Rust CPU reference evaluator for multi-net congestion & corridor
/// density accumulation.
pub fn run_wavefront_cpu(input: &WavefrontGridInput) -> Result<WavefrontOutput, String> {
    validate_wavefront_input(input)?;
    let nx = input.nx;
    let ny = input.ny;
    let plane = (nx as usize) * (ny as usize);
    let total = plane * (input.num_layers as usize);

    let mut demand_out = vec![0.0_f32; total];
    let mut congestion_out = vec![0.0_f32; total];
    let mut cost_out = vec![0.0_f32; total];
    let mut max_congestion = 0.0_f32;
    let mut total_overflow = 0.0_f32;

    for idx in 0..total {
        let layer = (idx / plane) as u32;
        let rem = idx - (layer as usize) * plane;
        let y = (rem / (nx as usize)) as u32;
        let x = (rem - (y as usize) * (nx as usize)) as u32;

        let mut demand = 0.0_f32;
        for net in &input.nets {
            let min_l = net.src_layer.min(net.dst_layer);
            let max_l = net.src_layer.max(net.dst_layer);
            if layer < min_l || layer > max_l {
                continue;
            }
            let min_x = net.src_x.min(net.dst_x);
            let max_x = net.src_x.max(net.dst_x);
            let min_y = net.src_y.min(net.dst_y);
            let max_y = net.src_y.max(net.dst_y);

            let dist_x = if x < min_x {
                min_x - x
            } else if x > max_x {
                x - max_x
            } else {
                0
            };
            let dist_y = if y < min_y {
                min_y - y
            } else if y > max_y {
                y - max_y
            } else {
                0
            };
            let d_box = dist_x.max(dist_y);
            if d_box > net.corridor_half_width {
                continue;
            }

            let span_l = ((max_l - min_l) + 1) as f32;
            if d_box == 0 {
                let span_x = (max_x - min_x) + 1;
                let span_y = (max_y - min_y) + 1;
                let on_hv = (y == net.src_y) || (x == net.dst_x);
                let on_vh = (x == net.src_x) || (y == net.dst_y);
                let l_prob =
                    (if on_hv { 0.5_f32 } else { 0.0 }) + (if on_vh { 0.5_f32 } else { 0.0 });
                let bbox_prob = ((span_x + span_y - 1) as f32) / ((span_x * span_y) as f32);
                let contrib = (0.5 * l_prob + 0.5 * bbox_prob) / span_l;
                demand += contrib * net.weight;
            } else {
                let halo = (0.25 / ((d_box as f32) + 1.0)) / span_l;
                demand += halo * net.weight;
            }
        }

        let cap = input.cell_capacity[idx];
        let (congestion, overflow) = if cap <= 1e-6 {
            (if demand > 0.0 { 100.0 + demand } else { 0.0 }, demand)
        } else {
            (demand / cap, (demand - cap).max(0.0))
        };
        let routing_cost = 1.0 + congestion * congestion;

        demand_out[idx] = demand;
        congestion_out[idx] = congestion;
        cost_out[idx] = routing_cost;
        max_congestion = max_congestion.max(congestion);
        total_overflow += overflow;
    }

    Ok(WavefrontOutput {
        nx: input.nx,
        ny: input.ny,
        num_layers: input.num_layers,
        demand: demand_out,
        congestion: congestion_out,
        routing_cost: cost_out,
        max_congestion,
        total_overflow,
        used_gpu: false,
    })
}

/// `wgpu` multi-net congestion & corridor density compute engine.
pub struct WgpuWavefrontEngine {
    ctx: GpuComputeContext,
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
}

impl WgpuWavefrontEngine {
    /// Compile the `WAVEFRONT_WGSL` compute pipeline on `ctx`.
    pub fn new(ctx: GpuComputeContext) -> Self {
        let module = ctx
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("sparksmith_wavefront_wgsl"),
                source: wgpu::ShaderSource::Wgsl(WAVEFRONT_WGSL.into()),
            });

        let bind_group_layout =
            ctx.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("sparksmith_wavefront_bgl"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: std::num::NonZeroU64::new(16),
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
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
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
                label: Some("sparksmith_wavefront_pl"),
                bind_group_layouts: &[Some(&bind_group_layout)],
                immediate_size: 0,
            });

        let pipeline = ctx
            .device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("sparksmith_wavefront_pipeline"),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some("accumulate_congestion"),
                compilation_options: Default::default(),
                cache: None,
            });

        Self {
            ctx,
            bind_group_layout,
            pipeline,
        }
    }

    /// Execute parallel multi-net congestion accumulation on the GPU.
    pub fn run(&self, input: &WavefrontGridInput) -> Result<WavefrontOutput, String> {
        validate_wavefront_input(input)?;
        let total = (input.nx as usize) * (input.ny as usize) * (input.num_layers as usize);

        let params_words = [
            input.nx,
            input.ny,
            input.num_layers,
            input.nets.len() as u32,
        ];
        let params_buf = self.ctx.create_buffer_init(
            "wavefront_params",
            &u32_slice_to_bytes(&params_words),
            wgpu::BufferUsages::UNIFORM,
        )?;
        let cap_buf = self.ctx.create_buffer_init(
            "wavefront_capacity",
            &f32_slice_to_bytes(&input.cell_capacity),
            wgpu::BufferUsages::STORAGE,
        )?;

        let mut net_words = Vec::with_capacity(input.nets.len().max(1) * 8);
        if input.nets.is_empty() {
            net_words.resize(8, 0u32);
        } else {
            for net in &input.nets {
                net_words.extend_from_slice(&[
                    net.src_x,
                    net.src_y,
                    net.src_layer,
                    net.dst_x,
                    net.dst_y,
                    net.dst_layer,
                    net.corridor_half_width,
                    net.weight.to_bits(),
                ]);
            }
        }
        let nets_buf = self.ctx.create_buffer_init(
            "wavefront_nets",
            &u32_slice_to_bytes(&net_words),
            wgpu::BufferUsages::STORAGE,
        )?;
        let out_buf = self.ctx.create_buffer_init(
            "wavefront_out",
            &vec![0u8; total * 16],
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        )?;

        let bg = self
            .ctx
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("wavefront_bg"),
                layout: &self.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: params_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: cap_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: nets_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: out_buf.as_entire_binding(),
                    },
                ],
            });

        let wg_x = (total as u32).div_ceil(64);
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("sparksmith_wavefront_enc"),
            });
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("wavefront_accumulate"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups(wg_x, 1, 1);
        }
        self.ctx.queue.submit([encoder.finish()]);

        let raw = self
            .ctx
            .readback_bytes("wavefront_readback", &out_buf, (total * 16) as u64)?;
        let floats = bytes_to_f32_vec(&raw);

        let mut demand = Vec::with_capacity(total);
        let mut congestion = Vec::with_capacity(total);
        let mut routing_cost = Vec::with_capacity(total);
        let mut max_congestion = 0.0_f32;
        let mut total_overflow = 0.0_f32;

        for c in floats.chunks_exact(4) {
            demand.push(c[0]);
            congestion.push(c[1]);
            routing_cost.push(c[2]);
            max_congestion = max_congestion.max(c[1]);
            total_overflow += c[3];
        }

        Ok(WavefrontOutput {
            nx: input.nx,
            ny: input.ny,
            num_layers: input.num_layers,
            demand,
            congestion,
            routing_cost,
            max_congestion,
            total_overflow,
            used_gpu: true,
        })
    }
}

/// Run multi-net wavefront congestion accumulation on GPU when `ctx` is `Some`,
/// falling back cleanly to the CPU reference when unavailable.
pub fn run_wavefront_with_fallback(
    ctx: Option<&GpuComputeContext>,
    input: &WavefrontGridInput,
) -> Result<WavefrontOutput, String> {
    if let Some(ctx) = ctx {
        let engine = WgpuWavefrontEngine::new(ctx.clone());
        if let Ok(out) = engine.run(input) {
            return Ok(out);
        }
    }
    run_wavefront_cpu(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_wavefront_input() -> WavefrontGridInput {
        let nx = 32u32;
        let ny = 24u32;
        let num_layers = 4u32;
        let total = (nx * ny * num_layers) as usize;
        let mut cell_capacity = vec![2.0_f32; total];
        // Add a blocked keepout obstacle on layer 0.
        for y in 10..14 {
            for x in 14..18 {
                cell_capacity[(y * nx + x) as usize] = 0.0;
            }
        }
        let mut nets = Vec::new();
        for k in 0..40u32 {
            nets.push(WavefrontNet {
                src_x: (k * 3) % (nx - 4) + 1,
                src_y: (k * 5) % (ny - 4) + 1,
                src_layer: k % 2,
                dst_x: (k * 7 + 11) % (nx - 4) + 1,
                dst_y: (k * 11 + 5) % (ny - 4) + 1,
                dst_layer: (k + 1) % num_layers,
                weight: 1.0 + (k % 3) as f32 * 0.5,
                corridor_half_width: (k % 3) + 1,
            });
        }
        WavefrontGridInput {
            nx,
            ny,
            num_layers,
            cell_capacity,
            nets,
        }
    }

    #[test]
    fn wavefront_cpu_accumulates_demand_and_obstacle_congestion() -> Result<(), String> {
        let input = sample_wavefront_input();
        let out = run_wavefront_cpu(&input)?;
        assert!(!out.used_gpu);
        assert!(out.max_congestion > 1.0);
        assert!(out.total_overflow > 0.0);
        assert!(out.routing_cost.iter().all(|&c| c >= 1.0));
        Ok(())
    }

    #[test]
    fn wavefront_gpu_matches_cpu_within_1e4() -> Result<(), String> {
        assert!(WAVEFRONT_WGSL.contains("@workgroup_size(64)"));
        let Some(ctx) = GpuComputeContext::try_headless() else {
            if std::env::var_os("SPARKSMITH_REQUIRE_GPU").is_some() {
                return Err("SPARKSMITH_REQUIRE_GPU set but no GPU adapter found".to_owned());
            }
            eprintln!("wavefront GPU parity skipped: no compute adapter");
            return Ok(());
        };
        let input = sample_wavefront_input();
        let cpu = run_wavefront_cpu(&input)?;
        let engine = WgpuWavefrontEngine::new(ctx.clone());
        let gpu = engine.run(&input)?;
        assert!(gpu.used_gpu);

        let mut max_d_err = 0.0_f32;
        let mut max_c_err = 0.0_f32;
        let mut max_cost_err = 0.0_f32;
        for i in 0..cpu.demand.len() {
            max_d_err = max_d_err.max((cpu.demand[i] - gpu.demand[i]).abs());
            max_c_err = max_c_err.max((cpu.congestion[i] - gpu.congestion[i]).abs());
            max_cost_err = max_cost_err.max((cpu.routing_cost[i] - gpu.routing_cost[i]).abs());
        }
        eprintln!(
            "wavefront parity ({}): max_d_err={max_d_err:.3e}, max_c_err={max_c_err:.3e}, max_cost_err={max_cost_err:.3e}",
            ctx.backend_name()
        );
        assert!(max_d_err < 1e-4, "demand mismatch: {max_d_err}");
        assert!(max_c_err < 1e-4, "congestion mismatch: {max_c_err}");
        assert!(max_cost_err < 1e-3, "routing cost mismatch: {max_cost_err}");
        Ok(())
    }
}
