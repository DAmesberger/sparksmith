//! GPU inference of the learned routing prior (`route.portal_prior`).
//!
//! One crate, four parts, all run-time parameterised by the model folder:
//!
//! - [`adapter`]: `Project` → the neutral [`board::Board`] the model reads
//!   (outline, four copper slots, pads with pin classes, nets, rules, diff
//!   pairs, drawn plane outlines, committed copper, keep-outs, courtyards).
//! - [`raster`]: the input contract (version 1: 16/7/12, version 2: 37/7/33
//!   input/context/cond) rendered in inference mode.
//! - [`engine`]: `model.json` + weights → a static op graph evaluated by WGSL
//!   compute kernels on `wgpu` (f16 or f32); the CPU reference is test-only.
//! - [`backend`]: [`backend::HotSwapPriorBackend`], the autorouter's
//!   `PortalPriorBackend`, reloading the model when its files change and
//!   predicting nothing (classical routing) without a GPU.
//!
//! No training data, dataset readers or file-format parsers of other tools
//! live here.
#![forbid(unsafe_code)]

pub mod adapter;
pub mod backend;
pub mod board;
pub mod engine;
pub mod raster;
pub mod tuning;

pub use backend::{
    DeviceSource, HotSwapPriorBackend, PriorRegistry, default_model_dir, resolve_model_dir,
};

#[cfg(test)]
mod tests;
