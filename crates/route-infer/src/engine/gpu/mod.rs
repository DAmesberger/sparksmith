//! wgpu compute backend (the product path).
//!
//! - Construct with the application's own `wgpu::Device` / `Queue`
//!   ([`GpuBackend::new`]) or let the backend open a headless adapter
//!   ([`GpuBackend::headless`], for CLI / tests / benches).
//! - Weights are uploaded once and stay resident; activation buffers are
//!   planned once for the maximum batch with liveness-based reuse.
//! - f16 storage (weights + activations, f32 accumulation) when the device has
//!   `SHADER_F16`, else f32. At most 6 storage buffers per kernel.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use wgpu::util::DeviceExt;

use crate::engine::error::{InferError, Result};
use crate::engine::graph::{InputSlot, Op, Prologue, TensorKind};
use crate::engine::{Model, OUT_CH, TensorInferBackend, TileInput, TileOutput, check_tile};

pub mod kernels;
use kernels::Kernel;

/// Storage precision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precision {
    /// f16 if the device supports `SHADER_F16`, else f32.
    Auto,
    F32,
    F16,
}

#[derive(Clone, Copy, Debug)]
pub struct GpuOptions {
    pub precision: Precision,
    /// Requested tiles per device batch (capped by device limits).
    pub max_batch: usize,
    /// Cap on activation memory, bytes (0 = 1/4 of the device's max buffer size × 4).
    pub max_activation_bytes: u64,
}

impl Default for GpuOptions {
    fn default() -> Self {
        GpuOptions {
            precision: Precision::Auto,
            max_batch: 8,
            max_activation_bytes: 2 << 30,
        }
    }
}

/// Largest batch the backend will plan for.
pub const MAX_BATCH: usize = 64;

struct OpExec {
    kernel: Kernel,
    bind: wgpu::BindGroup,
    uniform: wgpu::Buffer,
}

struct State {
    ops: Vec<OpExec>,
    input_buf: wgpu::Buffer,
    context_buf: wgpu::Buffer,
    cond_buf: wgpu::Buffer,
    out_buf: wgpu::Buffer,
    readback: wgpu::Buffer,
    last_batch: usize,
}

pub struct GpuBackend {
    model: Arc<Model>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipelines: HashMap<Kernel, wgpu::ComputePipeline>,
    f16: bool,
    max_batch: usize,
    adapter: String,
    activation_bytes: u64,
    weight_bytes: u64,
    state: Mutex<State>,
}

fn gpu_err(e: impl std::fmt::Display) -> InferError {
    InferError::Gpu(e.to_string())
}

/// Instance / adapter / device for standalone use (honours `WGPU_BACKEND`,
/// `WGPU_ADAPTER_NAME`, `WGPU_POWER_PREF`).
pub fn open_device(want_f16: bool) -> Result<(wgpu::Device, wgpu::Queue, String)> {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference:
            wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::HighPerformance),
        force_fallback_adapter: false,
        compatible_surface: None,
        ..Default::default()
    }))
    .map_err(|e| InferError::NoAdapter(e.to_string()))?;
    let info = adapter.get_info();
    if info.device_type == wgpu::DeviceType::Cpu {
        return Err(InferError::NoAdapter(format!(
            "only a software adapter was found ({})",
            info.name
        )));
    }
    let mut features = wgpu::Features::empty();
    if want_f16 && adapter.features().contains(wgpu::Features::SHADER_F16) {
        features |= wgpu::Features::SHADER_F16;
    }
    let al = adapter.limits();
    let mut limits = wgpu::Limits::downlevel_defaults();
    limits.max_storage_buffer_binding_size = al.max_storage_buffer_binding_size.min(1 << 31);
    limits.max_buffer_size = al.max_buffer_size.min(1 << 32);
    limits.max_compute_workgroup_storage_size = al.max_compute_workgroup_storage_size.min(32768);
    limits.max_storage_buffers_per_shader_stage = al.max_storage_buffers_per_shader_stage.min(8);
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("sparkroute-infer"),
        required_features: features,
        required_limits: limits,
        experimental_features: wgpu::ExperimentalFeatures::disabled(),
        memory_hints: wgpu::MemoryHints::Performance,
        trace: wgpu::Trace::Off,
    }))
    .map_err(|e| InferError::NoAdapter(e.to_string()))?;
    device.on_uncaptured_error(Arc::new(|e| {
        eprintln!("sparkroute-infer: uncaptured wgpu error: {e}")
    }));
    let desc = format!(
        "{} ({:?}, {:?}, driver {} {})",
        info.name, info.backend, info.device_type, info.driver, info.driver_info
    );
    Ok((device, queue, desc))
}

fn dispatch_1d(n: usize) -> (u32, u32, u32) {
    let groups = n.div_ceil(256).max(1);
    let x = groups.min(65535);
    (x as u32, groups.div_ceil(x) as u32, 1)
}

/// Kernel variant for conv / attention ops: tile shape by output width and
/// size. `SPARKROUTE_INFER_CONV=64|big|narrow|thin` forces one (tuning).
fn op_kernel(op: &Op, g: &crate::engine::graph::Graph) -> Kernel {
    match op {
        Op::Attn { q, heads, .. } => {
            Kernel::Attn(g.tensors.get(*q).map_or(1, |t| t.c / heads.max(&1)) as u32)
        }
        Op::Conv { cout, out, .. } => {
            let o = g.tensors.get(*out).map_or(0, |t| t.h * t.w);
            match std::env::var("SPARKROUTE_INFER_CONV").as_deref() {
                Ok("64") => Kernel::Conv,
                Ok("big") => Kernel::ConvBig,
                Ok("narrow") => Kernel::ConvNarrow,
                Ok("thin") => Kernel::ConvThin,
                _ if *cout <= 16 => Kernel::ConvThin,
                _ if *cout <= 32 => Kernel::ConvNarrow,
                _ if *cout >= 96 && o >= 64 * 64 => Kernel::ConvBig,
                _ => Kernel::Conv,
            }
        }
        _ => Kernel::Conv,
    }
}

/// Conv fast path: one (ky, kx) per K slice (slices are 8 or 16 deep).
fn conv_fast(cin: usize, k: usize) -> bool {
    k > 1 && cin.is_multiple_of(16)
}

/// Output tile (rows, cols) of a conv kernel.
fn conv_tile(k: Kernel) -> (usize, usize) {
    match k {
        Kernel::ConvBig => (128, 128),
        Kernel::ConvNarrow => (32, 128),
        Kernel::ConvThin => (16, 256),
        _ => (64, 64),
    }
}

fn round4(n: u64) -> u64 {
    n.div_ceil(4).max(4) * 4
}

impl GpuBackend {
    /// Open an own adapter/device (tests, CLI, benches).
    pub fn headless(model: Arc<Model>, opts: GpuOptions) -> Result<Self> {
        let (device, queue, desc) = open_device(opts.precision != Precision::F32)?;
        Self::with_description(model, device, queue, opts, desc)
    }

    /// Use the application's device and queue (e.g. `egui_wgpu::RenderState`'s).
    /// The device must allow compute and ≥ 6 storage buffers per stage;
    /// f16 is used only if it was created with `SHADER_F16`.
    pub fn new(
        model: Arc<Model>,
        device: wgpu::Device,
        queue: wgpu::Queue,
        opts: GpuOptions,
    ) -> Result<Self> {
        Self::with_description(model, device, queue, opts, "app device".into())
    }

    fn with_description(
        model: Arc<Model>,
        device: wgpu::Device,
        queue: wgpu::Queue,
        opts: GpuOptions,
        adapter: String,
    ) -> Result<Self> {
        let has_f16 = device.features().contains(wgpu::Features::SHADER_F16);
        let f16 = match opts.precision {
            Precision::F32 => false,
            Precision::Auto => has_f16,
            Precision::F16 if has_f16 => true,
            Precision::F16 => {
                return Err(InferError::NoAdapter(
                    "f16 requested but the device lacks SHADER_F16".into(),
                ));
            }
        };
        let lim = device.limits();
        if lim.max_storage_buffers_per_shader_stage < 6 {
            return Err(InferError::NoAdapter(format!(
                "needs 6 storage buffers per stage, device has {}",
                lim.max_storage_buffers_per_shader_stage
            )));
        }
        if lim.max_compute_workgroup_storage_size < 8192
            || lim.max_compute_invocations_per_workgroup < 256
        {
            return Err(InferError::NoAdapter(
                "needs 8 KiB workgroup memory and 256 invocations per workgroup".into(),
            ));
        }
        let g = &model.graph;
        let esz: u64 = if f16 { 2 } else { 4 };
        let max_bind = lim.max_storage_buffer_binding_size.min(lim.max_buffer_size);
        // per-tile bytes of every tensor; batch bounded by the largest one
        let tile_bytes = |k: TensorKind, n: usize| -> u64 {
            match k {
                TensorKind::Act => n as u64 * esz,
                TensorKind::Affine | TensorKind::Out => n as u64 * 4,
            }
        };
        let largest = g
            .tensors
            .iter()
            .map(|t| tile_bytes(t.kind, t.per_tile()))
            .max()
            .unwrap_or(1)
            .max(1);
        let mut max_batch = opts.max_batch.clamp(1, MAX_BATCH);
        max_batch = max_batch.min((max_bind / largest) as usize);
        // conv dispatch x = ceil(B·Ho·Wo / 64) must fit 65535 (smallest column tile is 64)
        let largest_hw = g
            .tensors
            .iter()
            .map(|t| t.h * t.w)
            .max()
            .unwrap_or(1)
            .max(1);
        max_batch = max_batch.min(65535 * 64 / largest_hw);
        if max_batch == 0 {
            return Err(InferError::TooLarge(format!(
                "one tile needs a {largest}-byte buffer, device allows {max_bind}"
            )));
        }
        for p in &g.params {
            if p.data.len() as u64 * esz > max_bind {
                return Err(InferError::TooLarge(format!(
                    "parameter {} exceeds the device's storage binding size",
                    p.name
                )));
            }
        }

        let scopes = ErrorScopesGuard::new(
            device.push_error_scope(wgpu::ErrorFilter::Validation),
            device.push_error_scope(wgpu::ErrorFilter::OutOfMemory),
        );
        let mut kinds: Vec<Kernel> = vec![
            Kernel::LoadU8,
            Kernel::LoadF32,
            Kernel::Norm,
            Kernel::Apply,
            Kernel::Linear,
            Kernel::Pool,
            Kernel::Concat,
            Kernel::HeadPost,
        ];
        for op in &g.ops {
            let k = op_kernel(op, g);
            if !kinds.contains(&k) {
                kinds.push(k);
            }
        }
        let mut pipelines = HashMap::new();
        for k in kinds {
            let src = k.source(f16);
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("sparkroute-infer"),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            });
            let pl = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("sparkroute-infer"),
                layout: None,
                module: &module,
                entry_point: Some("main"),
                compilation_options: Default::default(),
                cache: None,
            });
            pipelines.insert(k, pl);
        }

        // weights, resident
        let storage = wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC;
        let mut weight_bytes = 0u64;
        // conv weights on the fast path are stored (cout, ky, kx, cin)
        let mut permute: HashMap<usize, (usize, usize, usize)> = HashMap::new();
        for op in &g.ops {
            if let Op::Conv {
                w, cin, cout, k, ..
            } = op
                && conv_fast(*cin, *k)
            {
                permute.insert(*w, (*cout, *cin, *k));
            }
        }
        let params: Vec<wgpu::Buffer> = g
            .params
            .iter()
            .enumerate()
            .map(|(pi, p)| {
                let data: std::borrow::Cow<'_, [f32]> = match permute.get(&pi) {
                    Some(&(co, ci, k)) => {
                        let mut v = vec![0f32; p.data.len()];
                        for o in 0..co {
                            for c in 0..ci {
                                for r in 0..k * k {
                                    if let (Some(d), Some(s)) = (
                                        v.get_mut((o * k * k + r) * ci + c),
                                        p.data.get((o * ci + c) * k * k + r),
                                    ) {
                                        *d = *s;
                                    }
                                }
                            }
                        }
                        v.into()
                    }
                    None => p.data.as_slice().into(),
                };
                let mut bytes: Vec<u8> = if f16 {
                    data.iter()
                        .flat_map(|v| half::f16::from_f32(*v).to_le_bytes())
                        .collect()
                } else {
                    data.iter().flat_map(|v| v.to_le_bytes()).collect()
                };
                bytes.resize(round4(bytes.len() as u64) as usize, 0);
                weight_bytes += bytes.len() as u64;
                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some(&p.name),
                    contents: &bytes,
                    usage: storage,
                })
            })
            .collect();
        let dummy = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dummy"),
            size: 16,
            usage: storage,
            mapped_at_creation: false,
        });

        // activation plan: liveness-based reuse
        let last = g.last_use();
        let mut pool: Vec<(u64, wgpu::Buffer)> = vec![];
        let mut free: Vec<usize> = vec![];
        let mut assign: Vec<Option<usize>> = vec![None; g.tensors.len()];
        let mut activation_bytes = 0u64;
        for (i, op) in g.ops.iter().enumerate() {
            let t = op.output();
            let ti = g.tensors[t];
            let need = round4(tile_bytes(ti.kind, ti.per_tile()) * max_batch as u64);
            let pick = free
                .iter()
                .enumerate()
                .filter(|(_, b)| pool[**b].0 >= need)
                .min_by_key(|(_, b)| pool[**b].0)
                .map(|(fi, b)| (fi, *b));
            let slot = match pick {
                Some((fi, b)) => {
                    free.swap_remove(fi);
                    b
                }
                None => {
                    activation_bytes += need;
                    if activation_bytes > opts.max_activation_bytes.max(1 << 20) {
                        return Err(InferError::TooLarge(format!(
                            "activations need more than {} bytes at batch {max_batch}; lower max_batch",
                            opts.max_activation_bytes
                        )));
                    }
                    pool.push((
                        need,
                        device.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("act"),
                            size: need,
                            usage: storage,
                            mapped_at_creation: false,
                        }),
                    ));
                    pool.len() - 1
                }
            };
            assign[t] = Some(slot);
            for inp in op.inputs() {
                if last[inp] == i
                    && let Some(s) = assign[inp]
                    && !free.contains(&s)
                {
                    free.push(s);
                }
            }
        }
        let tb = |t: usize| -> Result<&wgpu::Buffer> {
            assign
                .get(t)
                .copied()
                .flatten()
                .and_then(|s| pool.get(s))
                .map(|(_, b)| b)
                .ok_or_else(|| InferError::Gpu(format!("tensor {t} has no buffer")))
        };
        let (tp, cp) = (g.tile_px as u64, g.context_px as u64);
        let mk = |label: &str, size: u64, usage: wgpu::BufferUsages| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: round4(size),
                usage,
                mapped_at_creation: false,
            })
        };
        let up = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;
        let arch = &model.manifest.architecture;
        let (nin, nctx, ncond) = (arch.in_ch as u64, arch.ctx_in as u64, arch.cond_in as u64);
        let input_buf = mk("input", nin * tp * tp * max_batch as u64, up);
        let context_buf = mk("context", nctx * cp * cp * max_batch as u64, up);
        let cond_buf = mk("cond", ncond * 4 * max_batch as u64, up);
        let out_bytes = OUT_CH as u64 * tp * tp * 4 * max_batch as u64;
        let readback = mk(
            "readback",
            out_bytes,
            wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        );

        let mut execs = vec![];
        for op in &g.ops {
            let (kernel, bufs): (Kernel, Vec<&wgpu::Buffer>) = match op {
                Op::Load { slot, out } => match slot {
                    InputSlot::Input => (Kernel::LoadU8, vec![&input_buf, tb(*out)?]),
                    InputSlot::Context => (Kernel::LoadU8, vec![&context_buf, tb(*out)?]),
                    InputSlot::Cond => (Kernel::LoadF32, vec![&cond_buf, tb(*out)?]),
                },
                Op::Conv {
                    x,
                    w,
                    b,
                    pro,
                    res,
                    out,
                    ..
                } => {
                    let aff = match pro {
                        Prologue::None => &dummy,
                        Prologue::Affine(a) | Prologue::AffineSilu(a) => tb(*a)?,
                    };
                    let r = match res {
                        Some(r) => tb(*r)?,
                        None => &dummy,
                    };
                    (
                        op_kernel(op, g),
                        vec![tb(*x)?, &params[*w], &params[*b], aff, r, tb(*out)?],
                    )
                }
                Op::Norm {
                    x,
                    gamma,
                    beta,
                    film,
                    out,
                    ..
                } => {
                    let f = match film {
                        Some(f) => tb(*f)?,
                        None => &dummy,
                    };
                    (
                        Kernel::Norm,
                        vec![tb(*x)?, &params[*gamma], &params[*beta], f, tb(*out)?],
                    )
                }
                Op::Apply { x, aff, out, .. } => {
                    (Kernel::Apply, vec![tb(*x)?, tb(*aff)?, tb(*out)?])
                }
                Op::Linear {
                    x, w, b, add, out, ..
                } => {
                    let a = match add {
                        Some(a) => tb(*a)?,
                        None => &dummy,
                    };
                    (
                        Kernel::Linear,
                        vec![tb(*x)?, &params[*w], &params[*b], a, tb(*out)?],
                    )
                }
                Op::Pool { x, out } => (Kernel::Pool, vec![tb(*x)?, tb(*out)?]),
                Op::Attn { q, kv, out, .. } => {
                    (op_kernel(op, g), vec![tb(*q)?, tb(*kv)?, tb(*out)?])
                }
                Op::Concat { a, b, out } => (Kernel::Concat, vec![tb(*a)?, tb(*b)?, tb(*out)?]),
                Op::HeadPost { x, out } => (Kernel::HeadPost, vec![tb(*x)?, tb(*out)?]),
            };
            let uniform = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("params"),
                size: 64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let pl = pipelines
                .get(&kernel)
                .ok_or_else(|| InferError::Gpu("pipeline missing".into()))?;
            let mut entries = vec![wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }];
            for (i, b) in bufs.iter().enumerate() {
                entries.push(wgpu::BindGroupEntry {
                    binding: i as u32 + 1,
                    resource: b.as_entire_binding(),
                });
            }
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pl.get_bind_group_layout(0),
                entries: &entries,
            });
            execs.push(OpExec {
                kernel,
                bind,
                uniform,
            });
        }
        let out_buf = tb(g.output)?.clone();
        if let Some(e) = scopes.finish() {
            return Err(InferError::Gpu(format!("setup: {e}")));
        }
        Ok(GpuBackend {
            model,
            device,
            queue,
            pipelines,
            f16,
            max_batch,
            adapter,
            activation_bytes,
            weight_bytes,
            state: Mutex::new(State {
                ops: execs,
                input_buf,
                context_buf,
                cond_buf,
                out_buf,
                readback,
                last_batch: 0,
            }),
        })
    }

    pub fn is_f16(&self) -> bool {
        self.f16
    }

    /// (weights, activations) bytes resident on the device.
    pub fn memory_bytes(&self) -> (u64, u64) {
        (self.weight_bytes, self.activation_bytes)
    }

    /// Uniform words and workgroup grid of one op for batch `nb`.
    fn op_params(&self, op: &Op, kernel: Kernel, nb: usize) -> ([u32; 16], (u32, u32, u32)) {
        let g = &self.model.graph;
        let ti = |t: usize| g.tensors[t];
        let mut u = [0u32; 16];
        let grid;
        match op {
            Op::Load { out, .. } => {
                let n = ti(*out).per_tile() * nb;
                u[0] = n as u32;
                grid = dispatch_1d(n);
            }
            Op::Conv {
                x,
                cin,
                cout,
                k,
                stride,
                pad,
                up,
                pro,
                res,
                out,
                ..
            } => {
                let (xi, oi) = (ti(*x), ti(*out));
                let n = nb * oi.h * oi.w;
                u[..14].copy_from_slice(&[
                    *cin as u32,
                    xi.h as u32,
                    xi.w as u32,
                    *cout as u32,
                    oi.h as u32,
                    oi.w as u32,
                    *k as u32,
                    *stride as u32,
                    *pad as u32,
                    u32::from(*up),
                    match pro {
                        Prologue::None => 0,
                        Prologue::Affine(_) => 1,
                        Prologue::AffineSilu(_) => 2,
                    },
                    u32::from(res.is_some()),
                    (*cin * *k * *k) as u32,
                    n as u32,
                ]);
                u[14] = u32::from(conv_fast(*cin, *k));
                let (tm, tn) = conv_tile(kernel);
                grid = (n.div_ceil(tn) as u32, cout.div_ceil(tm) as u32, 1);
            }
            Op::Norm {
                x,
                groups,
                eps,
                film,
                ..
            } => {
                let xi = ti(*x);
                u[..5].copy_from_slice(&[
                    xi.c as u32,
                    (xi.h * xi.w) as u32,
                    (xi.c / groups) as u32,
                    u32::from(film.is_some()),
                    eps.to_bits(),
                ]);
                grid = (*groups as u32, nb as u32, 1);
            }
            Op::Apply { x, silu, .. } => {
                let xi = ti(*x);
                let n = nb * xi.per_tile();
                u[..3].copy_from_slice(&[n as u32, (xi.h * xi.w) as u32, u32::from(*silu)]);
                grid = dispatch_1d(n);
            }
            Op::Linear {
                cin,
                cout,
                in_silu,
                add,
                out_silu,
                ..
            } => {
                let n = nb * cout;
                u[..6].copy_from_slice(&[
                    n as u32,
                    *cin as u32,
                    *cout as u32,
                    u32::from(*in_silu),
                    u32::from(add.is_some()),
                    u32::from(*out_silu),
                ]);
                grid = dispatch_1d(n);
            }
            Op::Pool { x, out } => {
                let (xi, oi) = (ti(*x), ti(*out));
                let n = nb * oi.per_tile();
                u[..5].copy_from_slice(&[
                    n as u32,
                    xi.h as u32,
                    xi.w as u32,
                    oi.h as u32,
                    oi.w as u32,
                ]);
                grid = dispatch_1d(n);
            }
            Op::Attn { q, kv, heads, .. } => {
                let (qi, ki) = (ti(*q), ti(*kv));
                let d = qi.c / heads;
                let nq = qi.h * qi.w;
                u[..5].copy_from_slice(&[
                    qi.c as u32,
                    nq as u32,
                    (ki.h * ki.w) as u32,
                    d as u32,
                    (1.0 / (d as f32).sqrt()).to_bits(),
                ]);
                grid = (nq.div_ceil(64) as u32, *heads as u32, nb as u32);
                let _ = d;
            }
            Op::Concat { a, b, .. } => {
                let (ai, bi) = (ti(*a), ti(*b));
                let n = nb * (ai.per_tile() + bi.per_tile());
                u[..4].copy_from_slice(&[n as u32, ai.c as u32, bi.c as u32, (ai.h * ai.w) as u32]);
                grid = dispatch_1d(n);
            }
            Op::HeadPost { out, .. } => {
                let oi = ti(*out);
                let n = nb * oi.h * oi.w;
                u[..2].copy_from_slice(&[n as u32, (oi.h * oi.w) as u32]);
                grid = dispatch_1d(n);
            }
        }
        (u, grid)
    }

    fn run(&self, tiles: &[TileInput<'_>]) -> Result<Vec<TileOutput>> {
        let nb = tiles.len();
        if nb == 0 {
            return Ok(vec![]);
        }
        let g = &self.model.graph;
        let mut st = self
            .state
            .lock()
            .map_err(|_| InferError::Gpu("backend state poisoned".into()))?;
        let scopes = ErrorScopesGuard::new(
            self.device.push_error_scope(wgpu::ErrorFilter::Validation),
            self.device
                .push_error_scope(wgpu::ErrorFilter::OutOfMemory),
        );
        let mut grids = Vec::with_capacity(g.ops.len());
        for (op, ex) in g.ops.iter().zip(&st.ops) {
            let (u, grid) = self.op_params(op, ex.kernel, nb);
            if st.last_batch != nb {
                let bytes: Vec<u8> = u.iter().flat_map(|v| v.to_le_bytes()).collect();
                self.queue.write_buffer(&ex.uniform, 0, &bytes);
            }
            grids.push(grid);
        }
        st.last_batch = nb;
        let pack = |parts: Vec<&[u8]>| -> Vec<u8> {
            let mut v: Vec<u8> = parts.concat();
            v.resize(round4(v.len() as u64) as usize, 0);
            v
        };
        self.queue.write_buffer(
            &st.input_buf,
            0,
            &pack(tiles.iter().map(|t| t.input).collect()),
        );
        self.queue.write_buffer(
            &st.context_buf,
            0,
            &pack(tiles.iter().map(|t| t.context).collect()),
        );
        let cond: Vec<u8> = tiles
            .iter()
            .flat_map(|t| t.cond.iter().flat_map(|v| v.to_le_bytes()))
            .collect();
        self.queue.write_buffer(&st.cond_buf, 0, &cond);

        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("sparkroute-infer"),
            });
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: None,
                timestamp_writes: None,
            });
            for (ex, grid) in st.ops.iter().zip(&grids) {
                let pl = self
                    .pipelines
                    .get(&ex.kernel)
                    .ok_or_else(|| InferError::Gpu("pipeline missing".into()))?;
                pass.set_pipeline(pl);
                pass.set_bind_group(0, &ex.bind, &[]);
                pass.dispatch_workgroups(grid.0, grid.1, grid.2);
            }
        }
        let tp = g.tile_px;
        let bytes = (nb * OUT_CH * tp * tp * 4) as u64;
        enc.copy_buffer_to_buffer(&st.out_buf, 0, &st.readback, 0, bytes);
        self.queue.submit([enc.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        let slice = st.readback.slice(0..bytes);
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _unmap_guard = MappedBufferGuard::new(&st.readback);
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(gpu_err)?;
        if let Some(e) = scopes.finish() {
            return Err(InferError::Gpu(format!("run: {e}")));
        }
        rx.recv().map_err(gpu_err)?.map_err(gpu_err)?;
        let out = {
            let view = slice.get_mapped_range().map_err(gpu_err)?;
            let per = OUT_CH * tp * tp;
            let all: Vec<f32> = view
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            all.chunks_exact(per)
                .map(|c| TileOutput {
                    tile_px: tp,
                    data: c.to_vec(),
                })
                .collect::<Vec<_>>()
        };
        drop(_unmap_guard);
        Ok(out)
    }
}

impl GpuBackend {
    /// Per-op wall time (ms, averaged over `reps` dispatches) for a batch of
    /// `tiles`; for tuning. Returns (op label, kernel, ms, GFLOP).
    pub fn profile(
        &self,
        tiles: &[TileInput<'_>],
        reps: usize,
    ) -> Result<Vec<(String, String, f64, f64)>> {
        let tiles = &tiles[..tiles.len().min(self.max_batch)];
        self.run(tiles)?; // uploads inputs, sets uniforms
        let g = &self.model.graph;
        let st = self
            .state
            .lock()
            .map_err(|_| InferError::Gpu("backend state poisoned".into()))?;
        let nb = tiles.len();
        let mut out = vec![];
        for (op, ex) in g.ops.iter().zip(&st.ops) {
            let (_, grid) = self.op_params(op, ex.kernel, nb);
            let pl = self
                .pipelines
                .get(&ex.kernel)
                .ok_or_else(|| InferError::Gpu("pipeline missing".into()))?;
            let t = std::time::Instant::now();
            let mut enc = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
            {
                let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: None,
                    timestamp_writes: None,
                });
                for _ in 0..reps.max(1) {
                    pass.set_pipeline(pl);
                    pass.set_bind_group(0, &ex.bind, &[]);
                    pass.dispatch_workgroups(grid.0, grid.1, grid.2);
                }
            }
            self.queue.submit([enc.finish()]);
            self.device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(gpu_err)?;
            let ms = t.elapsed().as_secs_f64() * 1e3 / reps.max(1) as f64;
            let flop = match op {
                Op::Conv {
                    cin, cout, k, out, ..
                } => {
                    let o = g.tensors[*out];
                    2.0 * (*cin * *cout * k * k * o.h * o.w * nb) as f64
                }
                Op::Attn { q, kv, .. } => {
                    let (qi, ki) = (g.tensors[*q], g.tensors[*kv]);
                    4.0 * (qi.c * qi.h * qi.w * ki.h * ki.w * nb) as f64
                }
                _ => 0.0,
            };
            let label = match op {
                Op::Conv {
                    cin,
                    cout,
                    k,
                    stride,
                    up,
                    out,
                    ..
                } => {
                    let o = g.tensors[*out];
                    format!(
                        "conv{k} {cin}->{cout} @{}x{} s{stride}{}",
                        o.h,
                        o.w,
                        if *up { " up" } else { "" }
                    )
                }
                other => format!("{:?}", std::mem::discriminant(other)).replace("Discriminant", ""),
            };
            out.push((label, format!("{:?}", ex.kernel), ms, flop / 1e9));
        }
        Ok(out)
    }
}

impl TensorInferBackend for GpuBackend {
    fn describe(&self) -> String {
        format!(
            "wgpu {} {} (batch {})",
            self.adapter,
            if self.f16 { "f16" } else { "f32" },
            self.max_batch
        )
    }

    fn max_batch(&self) -> usize {
        self.max_batch
    }

    fn model(&self) -> &Model {
        &self.model
    }

    fn infer(&self, tiles: &[TileInput<'_>]) -> Result<Vec<TileOutput>> {
        for t in tiles {
            check_tile(&self.model, t)?;
        }
        let mut out = Vec::with_capacity(tiles.len());
        for chunk in tiles.chunks(self.max_batch) {
            out.extend(self.run(chunk)?);
        }
        Ok(out)
    }
}

trait Unmappable {
    fn unmap_buffer(&self);
}

impl Unmappable for wgpu::Buffer {
    fn unmap_buffer(&self) {
        self.unmap();
    }
}

/// RAII drop guard that unconditionally unmaps a mapped (or pending-map)
/// readback buffer on every exit path, including early `?` error returns.
struct MappedBufferGuard<'a, B: Unmappable + ?Sized>(&'a B);

impl<'a, B: Unmappable + ?Sized> MappedBufferGuard<'a, B> {
    fn new(buffer: &'a B) -> Self {
        Self(buffer)
    }
}

impl<B: Unmappable + ?Sized> Drop for MappedBufferGuard<'_, B> {
    fn drop(&mut self) {
        self.0.unmap_buffer();
    }
}

trait PoppableScope {
    type Err;
    fn pop_blocking(self) -> Option<Self::Err>;
}

impl PoppableScope for wgpu::ErrorScopeGuard {
    type Err = wgpu::Error;

    fn pop_blocking(self) -> Option<wgpu::Error> {
        pollster::block_on(self.pop())
    }
}

/// RAII drop guard for a pushed `(outer, inner)` `wgpu` error-scope pair.
/// Pops in strict LIFO order (`inner` then `outer`) via [`Self::finish`] or
/// automatically on early error return so scopes never leak on a shared device.
struct ErrorScopesGuard<S: PoppableScope> {
    scopes: Option<(S, S)>,
}

impl<S: PoppableScope> ErrorScopesGuard<S> {
    fn new(outer: S, inner: S) -> Self {
        Self {
            scopes: Some((outer, inner)),
        }
    }

    fn finish(mut self) -> Option<S::Err> {
        let (outer, inner) = self.scopes.take()?;
        let inner_err = inner.pop_blocking();
        let outer_err = outer.pop_blocking();
        inner_err.or(outer_err)
    }
}

impl<S: PoppableScope> Drop for ErrorScopesGuard<S> {
    fn drop(&mut self) {
        if let Some((outer, inner)) = self.scopes.take() {
            let _ = inner.pop_blocking();
            let _ = outer.pop_blocking();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    struct FakeBuffer {
        unmaps: Cell<usize>,
    }

    impl FakeBuffer {
        fn new() -> Self {
            Self {
                unmaps: Cell::new(0),
            }
        }
    }

    impl Unmappable for FakeBuffer {
        fn unmap_buffer(&self) {
            self.unmaps.set(self.unmaps.get() + 1);
        }
    }

    struct FakeScope {
        name: &'static str,
        err: Option<&'static str>,
        log: Rc<RefCell<Vec<&'static str>>>,
    }

    impl PoppableScope for FakeScope {
        type Err = &'static str;

        fn pop_blocking(self) -> Option<Self::Err> {
            self.log.borrow_mut().push(self.name);
            self.err
        }
    }

    #[test]
    fn mapped_buffer_guard_unmaps_on_early_error_and_normal_return() {
        let buf = FakeBuffer::new();
        let run_with_early_err = || -> std::result::Result<(), &'static str> {
            let _guard = MappedBufferGuard::new(&buf);
            Err("simulated scope or recv error after map_async")
        };
        assert!(run_with_early_err().is_err());
        assert_eq!(buf.unmaps.get(), 1);

        let run_ok = || -> std::result::Result<usize, &'static str> {
            let _guard = MappedBufferGuard::new(&buf);
            Ok(42)
        };
        assert_eq!(run_ok(), Ok(42));
        assert_eq!(buf.unmaps.get(), 2);
    }

    #[test]
    fn error_scopes_guard_pops_lifo_on_early_error_and_finish() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let early_err = || -> std::result::Result<(), &'static str> {
            let _scopes = ErrorScopesGuard::new(
                FakeScope {
                    name: "validation",
                    err: None,
                    log: Rc::clone(&log),
                },
                FakeScope {
                    name: "oom",
                    err: None,
                    log: Rc::clone(&log),
                },
            );
            Err("early setup or dispatch error")
        };
        assert!(early_err().is_err());
        assert_eq!(*log.borrow(), vec!["oom", "validation"]);

        log.borrow_mut().clear();
        let scopes = ErrorScopesGuard::new(
            FakeScope {
                name: "validation",
                err: Some("val_err"),
                log: Rc::clone(&log),
            },
            FakeScope {
                name: "oom",
                err: None,
                log: Rc::clone(&log),
            },
        );
        assert_eq!(scopes.finish(), Some("val_err"));
        assert_eq!(*log.borrow(), vec!["oom", "validation"]);
    }
}
