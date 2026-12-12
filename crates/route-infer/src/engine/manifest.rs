//! `model.json`: the manifest the training exporter writes next to the weights.
use serde::{Deserialize, Serialize};

use crate::engine::error::{InferError, Result};

pub const MANIFEST_FORMAT: &str = "sparkroute-infer-manifest";
/// Manifest versions this runtime reads.
pub const MANIFEST_VERSION: u64 = 1;
/// Export-time folds this runtime expects (the exporter folds them into the weights).
pub const KNOWN_FOLDS: [&str; 1] = ["film_scale_plus_one"];
/// Largest manifest file accepted.
pub const MAX_MANIFEST_BYTES: u64 = 1 << 20;

/// Architecture hyper-parameters (the `CondUNet` the checkpoint was trained as).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Architecture {
    pub name: String,
    pub base: usize,
    pub mults: Vec<usize>,
    pub blocks: usize,
    pub emb: usize,
    pub attn_heads: usize,
    pub bottleneck_attn: usize,
    pub ctx_ch: usize,
    pub ctx_tokens: usize,
    pub in_ch: usize,
    pub ctx_in: usize,
    pub cond_in: usize,
    pub max_layers: usize,
    pub gn_max_groups: usize,
    pub gn_eps: f64,
}

impl Architecture {
    /// The training defaults with the given width / depth (used by benches),
    /// with the input sizes of the current contract (see [`Architecture::for_contract`]).
    #[allow(clippy::too_many_arguments)]
    pub fn unet(
        base: usize,
        mults: &[usize],
        blocks: usize,
        emb: usize,
        heads: usize,
        bottleneck_attn: usize,
        ctx_ch: usize,
        ctx_tokens: usize,
    ) -> Self {
        Architecture {
            name: "unet".into(),
            base,
            mults: mults.to_vec(),
            blocks,
            emb,
            attn_heads: heads,
            bottleneck_attn,
            ctx_ch,
            ctx_tokens,
            in_ch: crate::raster::INPUT_CHANNELS.len(),
            ctx_in: crate::raster::CONTEXT_CHANNELS.len(),
            cond_in: crate::raster::COND_FEATURES.len(),
            max_layers: 4,
            gn_max_groups: 32,
            gn_eps: 1e-5,
        }
    }

    /// The same architecture with the input sizes of contract `contract`.
    pub fn for_contract(mut self, contract: u32) -> Result<Self> {
        let (i, c, k) = contract_dims(contract)?;
        (self.in_ch, self.ctx_in, self.cond_in) = (i, c, k);
        Ok(self)
    }

    /// Bottleneck channels.
    pub fn bottleneck_ch(&self) -> usize {
        self.base * self.mults.last().copied().unwrap_or(1)
    }

    pub fn validate(&self) -> Result<()> {
        let bad = |m: String| Err(InferError::BadArchitecture(m));
        if self.name != "unet" {
            return Err(InferError::UnknownArchitecture(self.name.clone()));
        }
        if !(1..=512).contains(&self.base) {
            return bad(format!("base {} not in 1..=512", self.base));
        }
        if self.mults.is_empty()
            || self.mults.len() > 6
            || self.mults.iter().any(|m| !(1..=16).contains(m))
        {
            return bad(format!("mults {:?}: 1..=6 levels, each 1..=16", self.mults));
        }
        if !(1..=8).contains(&self.blocks) {
            return bad(format!("blocks {} not in 1..=8", self.blocks));
        }
        if !(1..=4096).contains(&self.emb) {
            return bad(format!("emb {} not in 1..=4096", self.emb));
        }
        if self.bottleneck_attn > 8 {
            return bad(format!("bottleneck_attn {} > 8", self.bottleneck_attn));
        }
        let c = self.bottleneck_ch();
        if self.attn_heads == 0
            || !c.is_multiple_of(self.attn_heads)
            || crate::engine::gpu::kernels::attn_lanes(c / self.attn_heads).is_none()
        {
            return bad(format!(
                "attn_heads {} must divide {c}; head dim must be <= 128 and split into <= 4 lanes of <= 32",
                self.attn_heads
            ));
        }
        if self.ctx_ch < 4 || !self.ctx_ch.is_multiple_of(4) || self.ctx_ch > 4096 {
            return bad(format!(
                "ctx_ch {} must be a multiple of 4 in 4..=4096",
                self.ctx_ch
            ));
        }
        if !(1..=32).contains(&self.ctx_tokens) {
            return bad(format!("ctx_tokens {} not in 1..=32", self.ctx_tokens));
        }
        let ok = crate::raster::CONTRACT_VERSIONS
            .iter()
            .any(|&v| contract_dims(v).is_ok_and(|d| d == (self.in_ch, self.ctx_in, self.cond_in)));
        if !ok || self.max_layers != 4 {
            return Err(InferError::ContractMismatch(format!(
                "in_ch/ctx_in/cond_in/max_layers = {}/{}/{}/{}, runtime implements 16/7/12/4 (contract 1) and 37/7/33/4 (contract 2)",
                self.in_ch, self.ctx_in, self.cond_in, self.max_layers
            )));
        }
        if self.gn_max_groups != 32 || !(self.gn_eps > 0.0 && self.gn_eps < 1e-2) {
            return bad("GroupNorm must be gn_max_groups 32 with a small eps".into());
        }
        Ok(())
    }
}

/// `(input, context, cond)` sizes of a contract version.
pub fn contract_dims(contract: u32) -> Result<(usize, usize, usize)> {
    match (
        crate::raster::input_channels(contract),
        crate::raster::context_channels(contract),
        crate::raster::cond_features(contract),
    ) {
        (Some(i), Some(c), Some(k)) => Ok((i.len(), c.len(), k.len())),
        _ => Err(InferError::UnsupportedContractVersion {
            manifest: u64::from(contract),
            runtime: crate::raster::CONTRACT_VERSION,
        }),
    }
}

/// Input contract and normalisation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputSpec {
    pub tile_px: usize,
    pub context_px: usize,
    pub pitch_mm: f64,
    #[serde(default = "zones_none")]
    pub zones: String,
    pub input_scale: f64,
    pub context_scale: f64,
    pub cond_scale: f64,
    pub input_channels: Vec<String>,
    pub context_channels: Vec<String>,
    pub cond_features: Vec<String>,
}

fn zones_none() -> String {
    "none".into()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeightsInfo {
    pub file: String,
    pub sha256: String,
    pub dtype: String,
    #[serde(default)]
    pub tensors: usize,
    #[serde(default)]
    pub params: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: String,
    pub manifest_version: u64,
    pub contract_version: u64,
    pub architecture: Architecture,
    pub input: InputSpec,
    pub outputs: serde_json::Value,
    #[serde(default)]
    pub folds: Vec<String>,
    pub weights: WeightsInfo,
    #[serde(default)]
    pub checkpoint: serde_json::Value,
    #[serde(default)]
    pub training_config: Option<String>,
}

impl Manifest {
    /// Parse and validate. Format and versions are checked before the body so an
    /// unknown version is reported as such, not as a missing field.
    pub fn parse(text: &str) -> Result<Self> {
        let v: serde_json::Value =
            serde_json::from_str(text).map_err(|e| InferError::Manifest(e.to_string()))?;
        let format = v.get("format").and_then(|f| f.as_str()).unwrap_or("");
        if format != MANIFEST_FORMAT {
            return Err(InferError::UnknownFormat(format.to_owned()));
        }
        let mv = v
            .get("manifest_version")
            .and_then(|x| x.as_u64())
            .ok_or_else(|| InferError::Manifest("manifest_version missing".into()))?;
        if mv != MANIFEST_VERSION {
            return Err(InferError::UnsupportedManifestVersion(mv));
        }
        let cv = v
            .get("contract_version")
            .and_then(|x| x.as_u64())
            .ok_or_else(|| InferError::Manifest("contract_version missing".into()))?;
        if !crate::raster::CONTRACT_VERSIONS
            .iter()
            .any(|&v| u64::from(v) == cv)
        {
            return Err(InferError::UnsupportedContractVersion {
                manifest: cv,
                runtime: crate::raster::CONTRACT_VERSION,
            });
        }
        let m: Manifest =
            serde_json::from_value(v).map_err(|e| InferError::Manifest(e.to_string()))?;
        m.validate()?;
        Ok(m)
    }

    /// Contract version as the rasteriser's type.
    pub fn contract(&self) -> u32 {
        u32::try_from(self.contract_version).unwrap_or(u32::MAX)
    }

    pub fn validate(&self) -> Result<()> {
        self.architecture.validate()?;
        let contract = self.contract();
        let dims = contract_dims(contract)?;
        let a = &self.architecture;
        if dims != (a.in_ch, a.ctx_in, a.cond_in) {
            return Err(InferError::ContractMismatch(format!(
                "contract {contract} needs in_ch/ctx_in/cond_in = {}/{}/{}, architecture has {}/{}/{}",
                dims.0, dims.1, dims.2, a.in_ch, a.ctx_in, a.cond_in
            )));
        }
        for f in &self.folds {
            if !KNOWN_FOLDS.contains(&f.as_str()) {
                return Err(InferError::UnknownFold(f.clone()));
            }
        }
        if !self.folds.iter().any(|f| f == "film_scale_plus_one") {
            return Err(InferError::ContractMismatch(
                "manifest lacks fold film_scale_plus_one (re-export the checkpoint)".into(),
            ));
        }
        let i = &self.input;
        fn names(v: &[String]) -> Vec<&str> {
            v.iter().map(String::as_str).collect()
        }
        if Some(names(&i.input_channels).as_slice()) != crate::raster::input_channels(contract)
            || Some(names(&i.context_channels).as_slice())
                != crate::raster::context_channels(contract)
            || Some(names(&i.cond_features).as_slice()) != crate::raster::cond_features(contract)
        {
            return Err(InferError::ContractMismatch(
                "channel / feature names differ from sparkroute_raster".into(),
            ));
        }
        let levels = self.architecture.mults.len();
        let div = 1usize << (levels - 1);
        if !(8..=1024).contains(&i.tile_px) || !i.tile_px.is_multiple_of(div) {
            return Err(InferError::BadArchitecture(format!(
                "tile_px {} must be in 8..=1024 and divisible by {div}",
                i.tile_px
            )));
        }
        if !(16..=1024).contains(&i.context_px) {
            return Err(InferError::BadArchitecture(format!(
                "context_px {} not in 16..=1024",
                i.context_px
            )));
        }
        if !(i.pitch_mm.is_finite() && (0.005..=10.0).contains(&i.pitch_mm)) {
            return Err(InferError::BadArchitecture(format!(
                "pitch_mm {}",
                i.pitch_mm
            )));
        }
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        if !close(i.input_scale, 1.0 / 255.0)
            || !close(i.context_scale, 1.0 / 255.0)
            || !close(i.cond_scale, 1.0)
        {
            return Err(InferError::ContractMismatch(
                "input normalisation must be u8/255 and cond as-is".into(),
            ));
        }
        if !matches!(i.zones.as_str(), "none" | "fill" | "outline") {
            return Err(InferError::ContractMismatch(format!("zones {:?}", i.zones)));
        }
        let o = &self.outputs;
        let field = |k: &str, f: &str| {
            o.get(k)
                .and_then(|x| x.get(f))
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        };
        let ok = o.get("channels").and_then(|x| x.as_u64()) == Some(13)
            && field("occ", "start") == 0
            && field("occ", "len") == 4
            && field("occ", "activation") == "sigmoid"
            && field("dir", "start") == 4
            && field("dir", "len") == 8
            && field("dir", "activation") == "l2norm_pairs"
            && field("via", "start") == 12
            && field("via", "len") == 1
            && field("via", "activation") == "sigmoid";
        if !ok {
            return Err(InferError::ContractMismatch(
                "outputs must be occ[0..4] sigmoid, dir[4..12] l2norm_pairs, via[12] sigmoid"
                    .into(),
            ));
        }
        if self.weights.dtype != "f32" {
            return Err(InferError::ContractMismatch(format!(
                "weights dtype {:?}, expected f32",
                self.weights.dtype
            )));
        }
        if self.weights.file.contains('/')
            || self.weights.file.contains('\\')
            || self.weights.file.starts_with('.')
        {
            return Err(InferError::Manifest(
                "weights.file must be a plain file name next to model.json".into(),
            ));
        }
        Ok(())
    }

    /// A manifest for randomly initialised weights (benches, tests), for the
    /// contract whose input sizes `architecture` has (the current one otherwise).
    pub fn synthetic(architecture: Architecture, tile_px: usize, context_px: usize) -> Self {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let contract = crate::raster::CONTRACT_VERSIONS
            .into_iter()
            .find(|&v| {
                contract_dims(v).is_ok_and(|d| {
                    d == (
                        architecture.in_ch,
                        architecture.ctx_in,
                        architecture.cond_in,
                    )
                })
            })
            .unwrap_or(crate::raster::CONTRACT_VERSION);
        let names =
            |f: fn(u32) -> Option<&'static [&'static str]>| s(f(contract).unwrap_or_default());
        Manifest {
            format: MANIFEST_FORMAT.into(),
            manifest_version: MANIFEST_VERSION,
            contract_version: u64::from(contract),
            architecture,
            input: InputSpec {
                tile_px,
                context_px,
                pitch_mm: 0.1,
                zones: "none".into(),
                input_scale: 1.0 / 255.0,
                context_scale: 1.0 / 255.0,
                cond_scale: 1.0,
                input_channels: names(crate::raster::input_channels),
                context_channels: names(crate::raster::context_channels),
                cond_features: names(crate::raster::cond_features),
            },
            outputs: serde_json::json!({
                "channels": 13,
                "occ": {"start": 0, "len": 4, "activation": "sigmoid"},
                "dir": {"start": 4, "len": 8, "activation": "l2norm_pairs", "eps": 1e-6},
                "via": {"start": 12, "len": 1, "activation": "sigmoid"},
            }),
            folds: vec!["film_scale_plus_one".into()],
            weights: WeightsInfo {
                file: "model.safetensors".into(),
                sha256: String::new(),
                dtype: "f32".into(),
                tensors: 0,
                params: 0,
            },
            checkpoint: serde_json::Value::Null,
            training_config: Some("synthetic".into()),
        }
    }
}
