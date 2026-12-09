//! Sparksmith's self-contained PCB studio renderer: studio IBL, SSAO, Khronos
//! PBR Neutral tone mapping, and the 5 static procedural PCB surface patterns
//! (`Solid`, `Weave`, `MaskPeel`, `MaskPeelOverWeave`, `Silkscreen`).
//!
//! Keeps Sparksmith permanently independent of any Solidcraft fork while
//! sharing vanilla upstream `solidcraft_viewport_gpu::view` geometry types
//! (`GpuScene`, `InstancedMesh`, `SharedTris`, `SceneBlock`).

pub mod heatmap;
pub mod ibl;
mod renderer;
pub mod scene;

#[allow(unused_imports)]
pub use heatmap::{PdnHeatmapMode, PdnHeatmapOverlay, encode_pdn_heatmap_rgba};
pub use ibl::{ProductLook, StudioEnvironment, StudioPreset};
pub use renderer::{PcbFrame, PcbRenderer, PcbViewportCallback};
pub use scene::{PcbScene, PcbSlot, PdnHeatmapSlot};
