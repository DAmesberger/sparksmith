//! Inference runtime for the routing prior (`CondUNet`).
//!
//! - [`Model::load`] reads `model.json` + `model.safetensors`, checks versions,
//!   sha256 and every tensor shape, and builds a static op [`graph::Graph`]
//!   from the manifest's architecture, tile and context sizes and contract (1
//!   or 2) at run time: a new checkpoint never needs a rebuild.
//! - [`TensorInferBackend`] runs batches of tiles: [`gpu::GpuBackend`] (wgpu
//!   compute, f16 or f32, the only product path) and, in unit tests only, a
//!   simple f32 CPU reference (`cpu::CpuBackend`) for parity checks.
//! - [`prior::net_prior`] / [`prior::board_prior`] tile a net's region with the
//!   rasteriser in inference mode, run the model and blend the tiles.

#[cfg(test)]
pub mod cpu;
pub mod error;
pub mod gpu;
pub mod graph;
pub mod manifest;
pub mod prior;

use std::path::Path;

use sha2::{Digest, Sha256};

pub use error::{InferError, Result};
pub use manifest::{Architecture, Manifest};
pub use prior::{NetPrior, PriorOptions, board_prior, net_prior};

/// Largest weights file accepted (v1 is ~420 MB in f32).
pub const MAX_WEIGHTS_BYTES: u64 = 2 << 30;
/// Largest single tensor (elements).
pub const MAX_TENSOR_ELEMS: usize = 1 << 28;
/// Output channels: occ 4, dir 8, via 1.
pub const OUT_CH: usize = 13;

/// A loaded, validated model.
#[derive(Clone, Debug)]
pub struct Model {
    pub manifest: Manifest,
    pub graph: graph::Graph,
}

impl Model {
    /// Load `dir/model.json` (or a path to the manifest itself) and its weights.
    pub fn load(path: &Path) -> Result<Model> {
        let mpath = if path.is_dir() {
            path.join("model.json")
        } else {
            path.to_path_buf()
        };
        let text = read_bounded(&mpath, manifest::MAX_MANIFEST_BYTES)?;
        let text = String::from_utf8(text).map_err(|e| InferError::Manifest(e.to_string()))?;
        let manifest = Manifest::parse(&text)?;
        let dir = mpath.parent().unwrap_or(Path::new("."));
        let wpath = dir.join(&manifest.weights.file);
        let bytes = read_bounded(&wpath, MAX_WEIGHTS_BYTES)?;
        let actual = hex(&Sha256::digest(&bytes));
        if !actual.eq_ignore_ascii_case(&manifest.weights.sha256) {
            return Err(InferError::Sha256Mismatch {
                expected: manifest.weights.sha256.clone(),
                actual,
            });
        }
        let weights = parse_safetensors(&bytes)?;
        Self::from_parts(manifest, weights)
    }

    pub fn from_parts(manifest: Manifest, weights: graph::WeightMap) -> Result<Model> {
        manifest.validate()?;
        let graph = graph::Graph::build(
            &manifest.architecture,
            manifest.input.tile_px,
            manifest.input.context_px,
            weights,
        )?;
        Ok(Model { manifest, graph })
    }

    /// Random weights for `architecture` (benches, smoke tests); the contract
    /// follows the architecture's input sizes.
    pub fn random(
        architecture: Architecture,
        tile_px: usize,
        context_px: usize,
        seed: u64,
    ) -> Result<Model> {
        let manifest = Manifest::synthetic(architecture, tile_px, context_px);
        manifest.validate()?;
        let w = graph::random_weights(&manifest.architecture, tile_px, context_px, seed)?;
        Self::from_parts(manifest, w)
    }

    pub fn tile_px(&self) -> usize {
        self.manifest.input.tile_px
    }

    pub fn context_px(&self) -> usize {
        self.manifest.input.context_px
    }
}

fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    let io = |e: std::io::Error| InferError::Io {
        path: path.display().to_string(),
        detail: e.to_string(),
    };
    let len = std::fs::metadata(path).map_err(io)?.len();
    if len > max {
        return Err(InferError::TooLarge(format!(
            "{} is {len} bytes (max {max})",
            path.display()
        )));
    }
    std::fs::read(path).map_err(io)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Parse a safetensors buffer into f32 tensors (f16 / bf16 are widened).
pub fn parse_safetensors(bytes: &[u8]) -> Result<graph::WeightMap> {
    use safetensors::{Dtype, SafeTensors};
    let st = SafeTensors::deserialize(bytes).map_err(|e| InferError::Safetensors(e.to_string()))?;
    let mut out = graph::WeightMap::new();
    for (name, view) in st.tensors() {
        let shape = view.shape().to_vec();
        if shape.len() > 4 {
            return Err(InferError::TensorShape {
                name,
                expected: vec![],
                actual: shape,
            });
        }
        let n = shape
            .iter()
            .try_fold(1usize, |a, &d| a.checked_mul(d))
            .unwrap_or(usize::MAX);
        if n > MAX_TENSOR_ELEMS {
            return Err(InferError::TooLarge(format!(
                "tensor {name} has {n} elements"
            )));
        }
        let d = view.data();
        let data: Vec<f32> = match view.dtype() {
            Dtype::F32 => d
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
            Dtype::F16 => d
                .chunks_exact(2)
                .map(|c| half::f16::from_le_bytes([c[0], c[1]]).to_f32())
                .collect(),
            Dtype::BF16 => d
                .chunks_exact(2)
                .map(|c| half::bf16::from_le_bytes([c[0], c[1]]).to_f32())
                .collect(),
            other => {
                return Err(InferError::Safetensors(format!(
                    "tensor {name}: unsupported dtype {other:?}"
                )));
            }
        };
        if data.len() != n {
            return Err(InferError::Safetensors(format!(
                "tensor {name}: {} values for shape {shape:?}",
                data.len()
            )));
        }
        out.insert(name, (shape, data));
    }
    Ok(out)
}

/// One tile as rendered by `sparkroute_raster` (borrowed). Sizes follow the
/// model's contract: `[37, T, T]` / `[7, C, C]` / `[33]` (contract 2) or
/// `[16, T, T]` / `[7, C, C]` / `[12]` (contract 1).
#[derive(Clone, Copy, Debug)]
pub struct TileInput<'a> {
    /// `[in_ch, T, T]` u8 0/255.
    pub input: &'a [u8],
    /// `[ctx_in, C, C]` u8 0/255.
    pub context: &'a [u8],
    /// `[cond_in]`.
    pub cond: &'a [f32],
}

/// Model output for one tile: `[13, T, T]` f32, channels 0..4 = P(occ) per
/// layer slot, 4..12 = unit `(cos 2θ, sin 2θ)` per slot, 12 = P(via).
#[derive(Clone, Debug, PartialEq)]
pub struct TileOutput {
    pub tile_px: usize,
    pub data: Vec<f32>,
}

impl TileOutput {
    fn plane(&self, c: usize, n: usize) -> &[f32] {
        let hw = self.tile_px * self.tile_px;
        self.data.get(c * hw..(c + n) * hw).unwrap_or_default()
    }
    /// `[4, T, T]`
    pub fn occ(&self) -> &[f32] {
        self.plane(0, 4)
    }
    /// `[8, T, T]` (= `[4, 2, T, T]`)
    pub fn dir(&self) -> &[f32] {
        self.plane(4, 8)
    }
    /// `[T, T]`
    pub fn via(&self) -> &[f32] {
        self.plane(12, 1)
    }
}

/// A tensor runtime that evaluates the model on batches of tiles. A wgpu
/// backend and a CPU reference implement it; callers never see which.
pub trait TensorInferBackend: Send + Sync {
    /// Human-readable backend / device / precision.
    fn describe(&self) -> String;
    /// Tiles per device batch (callers may pass more; they are chunked).
    fn max_batch(&self) -> usize;
    fn model(&self) -> &Model;
    /// Run the model on `tiles`, returning one output per tile in order.
    fn infer(&self, tiles: &[TileInput<'_>]) -> Result<Vec<TileOutput>>;
}

/// Check a tile against the model's sizes.
pub fn check_tile(model: &Model, t: &TileInput<'_>) -> Result<()> {
    let (tp, cp) = (model.tile_px(), model.context_px());
    let a = &model.manifest.architecture;
    if t.input.len() != a.in_ch * tp * tp {
        return Err(InferError::BadInput(format!(
            "input has {} bytes, expected {}x{tp}x{tp}",
            t.input.len(),
            a.in_ch
        )));
    }
    if t.context.len() != a.ctx_in * cp * cp {
        return Err(InferError::BadInput(format!(
            "context has {} bytes, expected {}x{cp}x{cp}",
            t.context.len(),
            a.ctx_in
        )));
    }
    if t.cond.len() != a.cond_in {
        return Err(InferError::BadInput(format!(
            "cond has {} values, expected {}",
            t.cond.len(),
            a.cond_in
        )));
    }
    if !t.cond.iter().all(|v| v.is_finite()) {
        return Err(InferError::BadInput("cond has non-finite values".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
