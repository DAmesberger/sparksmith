//! Offline-first `wgpu` GPU compute engine (Metal / Vulkan / DX12) with
//! automatic CPU fallback.
//!
//! Borrows `egui_wgpu::RenderState`'s `wgpu::Device` & `wgpu::Queue` in the
//! desktop window, or probes a headless `wgpu::Instance` adapter for batch /
//! automated runs. Whenever no compute-capable adapter is available, context
//! creation returns `None` cleanly without panicking and callers fall back to
//! the exact pure-Rust CPU reference evaluators.

#![allow(dead_code)]

pub mod adapters;
pub mod flow_place;
pub mod pdn_pcg;
pub mod wavefront;

use egui_wgpu::wgpu;
use std::sync::Arc;

/// Shared `wgpu` compute context for GPU-accelerated placement, PDN IR-drop
/// solving, and multi-net routing congestion estimation.
#[derive(Clone)]
pub struct GpuComputeContext {
    pub device: Arc<wgpu::Device>,
    pub queue: Arc<wgpu::Queue>,
    pub backend: wgpu::Backend,
}

impl GpuComputeContext {
    /// Wrap an existing `wgpu::Device` and `wgpu::Queue` (for example borrowed
    /// from `egui_wgpu::RenderState`).
    pub fn from_device_queue(device: Arc<wgpu::Device>, queue: Arc<wgpu::Queue>) -> Self {
        Self {
            device,
            queue,
            backend: wgpu::Backend::Noop,
        }
    }

    /// Wrap an existing `wgpu::Device` and `wgpu::Queue` with an explicit
    /// backend tag.
    pub fn from_device_queue_with_backend(
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        backend: wgpu::Backend,
    ) -> Self {
        Self {
            device,
            queue,
            backend,
        }
    }

    /// Borrow the active `wgpu::Device` and `wgpu::Queue` from an
    /// `egui_wgpu::RenderState`.
    pub fn from_render_state(rs: &egui_wgpu::RenderState) -> Self {
        let backend = rs.adapter.get_info().backend;
        Self {
            device: Arc::new(rs.device.clone()),
            queue: Arc::new(rs.queue.clone()),
            backend,
        }
    }

    /// Probe a headless `wgpu` adapter (hardware first, then software fallback)
    /// that supports compute shaders. Returns `None` cleanly if no adapter is
    /// available or compute shaders are unsupported.
    pub fn try_headless() -> Option<Self> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        desc.backends = wgpu::Backends::PRIMARY;
        let instance = wgpu::Instance::new(desc);

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .or_else(|_| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: None,
                force_fallback_adapter: true,
                ..Default::default()
            }))
        })
        .ok()?;

        let caps = adapter.get_downlevel_capabilities();
        if !caps
            .flags
            .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
        {
            return None;
        }

        let info = adapter.get_info();
        let adapter_limits = adapter.limits();
        let mut required_limits =
            wgpu::Limits::downlevel_defaults().using_resolution(adapter_limits.clone());
        required_limits.max_storage_buffers_per_shader_stage =
            adapter_limits.max_storage_buffers_per_shader_stage.min(8);
        required_limits.max_storage_buffer_binding_size =
            adapter_limits.max_storage_buffer_binding_size;
        required_limits.max_buffer_size = adapter_limits.max_buffer_size;
        required_limits.max_compute_workgroups_per_dimension =
            adapter_limits.max_compute_workgroups_per_dimension;

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("sparksmith_gpu_compute"),
            required_features: wgpu::Features::empty(),
            required_limits,
            ..Default::default()
        }))
        .ok()?;

        Some(Self {
            device: Arc::new(device),
            queue: Arc::new(queue),
            backend: info.backend,
        })
    }

    /// Human-readable backend name without debug formatting.
    pub fn backend_name(&self) -> &'static str {
        match self.backend {
            wgpu::Backend::Vulkan => "Vulkan",
            wgpu::Backend::Metal => "Metal",
            wgpu::Backend::Dx12 => "DX12",
            wgpu::Backend::Gl => "OpenGL",
            wgpu::Backend::BrowserWebGpu => "WebGPU",
            wgpu::Backend::Noop => "Noop",
        }
    }

    /// Create a GPU buffer initialized with `contents` (padded to at least 16
    /// bytes and aligned to `COPY_BUFFER_ALIGNMENT`).
    pub(crate) fn create_buffer_init(
        &self,
        label: &str,
        contents: &[u8],
        usage: wgpu::BufferUsages,
    ) -> Result<wgpu::Buffer, String> {
        let align = (wgpu::COPY_BUFFER_ALIGNMENT as usize).max(4);
        let padded = (contents.len().div_ceil(align) * align).max(16);
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: padded as u64,
            usage,
            mapped_at_creation: true,
        });
        {
            let mut range = buffer
                .get_mapped_range_mut(..padded as u64)
                .map_err(|_| format!("failed to map initial GPU buffer {label}"))?;
            if !contents.is_empty() {
                range.slice(..contents.len()).copy_from_slice(contents);
            }
        }
        buffer.unmap();
        Ok(buffer)
    }

    /// Copy `byte_len` bytes from `src` into a CPU-readable staging buffer and
    /// return the raw bytes synchronously.
    pub(crate) fn readback_bytes(
        &self,
        label: &str,
        src: &wgpu::Buffer,
        byte_len: u64,
    ) -> Result<Vec<u8>, String> {
        let align = wgpu::COPY_BUFFER_ALIGNMENT.max(4);
        let copy_len = byte_len.div_ceil(align) * align;
        if copy_len == 0 {
            return Ok(Vec::new());
        }
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: copy_len,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some(label),
            });
        encoder.copy_buffer_to_buffer(src, 0, &staging, 0, copy_len);
        self.queue.submit([encoder.finish()]);

        let slice = staging.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|_| format!("GPU device poll failed during readback {label}"))?;
        let map_res = rx
            .recv()
            .map_err(|_| format!("GPU map callback channel closed for {label}"))?;
        map_res.map_err(|_| format!("GPU buffer map failed for {label}"))?;

        let out = {
            let view = slice
                .get_mapped_range()
                .map_err(|_| format!("failed to read mapped GPU buffer {label}"))?;
            let target = usize::try_from(byte_len)
                .map_err(|_| format!("buffer size overflow for {label}"))?;
            view.get(..target)
                .ok_or_else(|| format!("mapped GPU buffer too small for {label}"))?
                .to_vec()
        };
        staging.unmap();
        Ok(out)
    }
}

/// Convert a slice of `f32` values into tightly packed little-endian bytes.
pub(crate) fn f32_slice_to_bytes(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for &v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Convert a slice of `u32` values into tightly packed little-endian bytes.
pub(crate) fn u32_slice_to_bytes(values: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for &v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Parse little-endian bytes into `Vec<f32>`.
pub(crate) fn bytes_to_f32_vec(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_probe_never_panics() {
        match GpuComputeContext::try_headless() {
            Some(ctx) => {
                eprintln!(
                    "gpu_compute: headless adapter ready on backend {}",
                    ctx.backend_name()
                );
                let wrapped = GpuComputeContext::from_device_queue(
                    Arc::clone(&ctx.device),
                    Arc::clone(&ctx.queue),
                );
                assert_eq!(wrapped.backend_name(), "Noop");
            }
            None => {
                eprintln!("gpu_compute: no compute adapter available; CPU fallback active");
            }
        }
    }
}
