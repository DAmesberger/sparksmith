//! Sparksmith's self-contained studio-grade PCB photorealistic renderer:
//! `2048²` directional PCSS shadow map + switchable studio floor, dual-radius
//! horizon GTAO with bilateral blur, `256³` studio IBL (`MacroTent`,
//! `Contrast`, `Product`, `Soft`), blurred `2048²` copper-height normal relief
//! under solder mask, `Rgba16Float` HDR + `4×` MSAA (with automatic `1×`
//! fallback), fullscreen AgX Studio tone mapping (tack-sharp edge-to-edge,
//! zero shallow DoF blur), and calibrated procedural PCB surface patterns
//! (`Solid`, `Weave`, `MaskPeel`, `MaskPeelOverWeave`, `Silkscreen`,
//! `BrushedMetal`, `EdmMicroGrain`).
//!
//! Keeps Sparksmith permanently independent of any Solidcraft fork while
//! sharing vanilla upstream `solidcraft_viewport_gpu::view` geometry types
//! (`GpuScene`, `InstancedMesh`, `SharedTris`, `SceneBlock`).

pub mod assembly_overlay;
pub mod copper_relief;
pub mod heatmap;
pub mod ibl;
mod renderer;
pub mod scene;
pub mod studio_render;

pub use assembly_overlay::{
    AssemblyGizmo, AssemblyOverlay, CollisionBox, CollisionSeverity, GizmoAxis, GizmoMode,
    KeepoutOverlay, MatingPlugOverlay, MeasureDimension, PortGizmo, PortGizmoStatus, SnapGuide,
};
pub use copper_relief::CopperReliefMap;
#[allow(unused_imports)]
pub use heatmap::{PdnHeatmapMode, PdnHeatmapOverlay, encode_pdn_heatmap_rgba};
pub use ibl::{ProductLook, StudioEnvironment, StudioPreset, StudioRoom};
pub use renderer::{PcbFrame, PcbRenderer, PcbViewportCallback};
#[cfg(test)]
pub use scene::HDR_BLOOM_THRESHOLD;
pub use scene::{FollowNetGlowPreset, PcbScene, PcbSlot, PdnHeatmapSlot};
pub use studio_render::{
    StudioBitDepth, StudioCameraPreset, StudioRenderOptions, StudioRenderWatch, StudioResolution,
    StudioSamples, render_studio_png,
};
