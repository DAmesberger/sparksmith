//! CPU-side PCB material shading scene published alongside `GpuScene`.
//!
//! Keeps all 5 fixed PCB material patterns (`None`/`Solid`, `Weave`,
//! `MaskPeel`, `MaskPeelOverWeave`, `Silkscreen`) in a flat, typed material
//! table (48 bytes per material) so the GPU shader evaluates them directly
//! without runtime node-graph lowering or dynamic shader compilation.

use sparksmith_solidcraft::look_graph::{LookKey, LoweredLook};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Vertex stride of the streamed PCB material buffer: position (12), normal
/// (12), material index (4).
pub const PCB_VERTEX_SIZE: usize = 28;

/// Maximum distinct PCB materials in one 16 KiB uniform page (`1024 / 3`).
pub const MAX_PCB_MATERIALS: usize = 341;

/// PCB material overlay data published in lockstep with a model `GpuScene`.
#[derive(Clone, Default)]
pub struct PcbScene {
    /// Distinct lowered materials for this scene (indexed by `mat_idx`).
    pub materials: Vec<LoweredLook>,
    /// Interning map `(LookKey -> mat_idx)` so identical looks share one slot.
    index: HashMap<LookKey, u32>,
    /// World-space shaded vertices (`PCB_VERTEX_SIZE` bytes each).
    pub vertices: Vec<u8>,
    /// Material index per non-faded `InstancedMesh::key`.
    pub instanced_materials: HashMap<u64, u32>,
}

impl PcbScene {
    /// Intern `look` under `key`, returning its material index (clamped to the
    /// uniform page capacity).
    pub fn material(&mut self, key: LookKey, look: &LoweredLook) -> u32 {
        if let Some(&idx) = self.index.get(&key) {
            return idx;
        }
        if self.materials.len() >= MAX_PCB_MATERIALS {
            return 0;
        }
        let idx = self.materials.len() as u32;
        self.materials.push(look.clone());
        self.index.insert(key, idx);
        idx
    }

    /// Append one shaded vertex (`pos`, `normal`, `mat_idx`) to the stream.
    pub fn vertex(&mut self, mat_idx: u32, pos: [f32; 3], normal: [f32; 3]) {
        for v in pos.iter().chain(&normal) {
            self.vertices.extend_from_slice(&v.to_le_bytes());
        }
        self.vertices.extend_from_slice(&mat_idx.to_le_bytes());
    }

    /// Bytes currently in the streamed PCB material vertex buffer.
    pub fn stream_bytes(&self) -> usize {
        self.vertices.len()
    }

    /// Whether the scene has any shaded PCB material geometry (streamed or
    /// instanced).
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.vertices.is_empty() && self.instanced_materials.is_empty()
    }

    /// Pack the material table into a 16 KiB uniform buffer (`array<vec4<f32>, 1024>`).
    pub fn pack_materials(&self) -> Vec<u8> {
        let mut out = vec![0u8; super::ibl::MATERIAL_BUF_BYTES as usize];
        for (i, mat) in self.materials.iter().take(MAX_PCB_MATERIALS).enumerate() {
            let words = mat.uniform_f32();
            let base = i * 48;
            for (k, w) in words.iter().enumerate() {
                let at = base + k * 4;
                if at + 4 <= out.len() {
                    out[at..at + 4].copy_from_slice(&w.to_le_bytes());
                }
            }
        }
        out
    }
}

/// Slot carrying the latest published [`PcbScene`] from the UI thread to
/// [`super::PcbRenderer`].
pub type PcbSlot = Arc<Mutex<Option<PcbScene>>>;

/// Slot carrying the latest published [`super::heatmap::PdnHeatmapOverlay`]
/// from the UI thread to [`super::PcbRenderer`] without rebuilding geometry.
pub type PdnHeatmapSlot = Arc<Mutex<Option<super::heatmap::PdnHeatmapOverlay>>>;
