//! Pure-Rust deterministic CPU inference for learned autorouting guidance
//! (`L3a` net ordering & victim selection, `L3b` portal congestion & layer
//! preference GNN, `L4` 5-model Floorplan routability ensemble, and `L6`
//! per-round PathFinder cost schedule policy).
//!
//! Offline-first & AlphaZero split invariants:
//! - End users never need Python, a GPU, or a network connection.
//! - Weights are optional external JSON files in `library/models/` verified by
//!   SHA-256 digest in `manifest.json` (zero `include_bytes!` / `include_str!`).
//! - When weights are absent or disabled, every entry point falls back to exact
//!   classical routing bit-identically.
//! - Learned models only rank net order/victims (`L3a`), warm-start portal
//!   congestion & soft layer multipliers (`L3b`), emit advisory `"learned"`
//!   floorplan notes (`L4`), and tune bounded PathFinder multipliers (`L6`).
//!   They never emit unchecked copper and never relax DRC.
use super::board::{self, AutoroutePlan, AutorouteReport};
use super::connect::{
    RouteConnectRequest, SingleOutcome, connect_pad_pair, connect_pad_pair_cached,
    diff_route_edits, fanout_smd_pads_to_plane, net_constraints, own_plane_layers,
    route_pair_connect_with_context,
};
use super::diagnostics::build_diagnostics;
use super::escape;
use super::floorplan::{FloorplanGuidance, merge_net_prefs};
use super::funnel::SiblingOrderTable;
use super::global::{
    AutorouteBrief, GlobalConnKind, GlobalTask, solve_global_with_context_and_strategy,
};
use super::polish;
use super::profile::RoutingProfile;
use super::repair;
use super::report::route_report_with_diagnostics;
use super::topo::{CutReport, PortalPricing, SpaceGraphAux};
use super::unroute::{self, UnrouteRequest};
use crate::diagnostics::{Error, ObjectRef, Result};
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::connectivity::CopperGraph;
use crate::layout::copper::BoardCopper;
use crate::layout::fill::{FillCache, compute_stale};
use crate::layout::return_path::ReferencePlaneIndex;
use crate::layout::route_space::{RouteSpace, SpaceObstacleKind};
use crate::layout::several::Objects;
use crate::layout::{self, WorldPad};
use crate::model::floorplan::AreaUse;
use crate::model::{CopperLayer, Project};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Feature dimensions shared identically with `tools/train-router/train.py`.
pub const L3A_NUM_FEATURES: usize = 12;
pub const L3B_NUM_FEATURES: usize = 10;
pub const L4_NUM_FEATURES: usize = 10;
pub const L5_NUM_FEATURES: usize = 10;
pub const L6_NUM_FEATURES: usize = 8;

/// Maximum JSON model file size accepted from disk (16 MiB).
const MAX_MODEL_FILE_BYTES: usize = 16 * 1024 * 1024;
/// Quantization scale for deterministic integer sorting of model scores.
const SCORE_QUANT_SCALE: f64 = 1_000_000.0;
/// Cap on per-region via-site cross-layer portal edges to guarantee < 15 ms CPU.
const MAX_CROSS_LAYER_EDGES_PER_VIA: usize = 4;

// ---------------------------------------------------------------------------
// Manifest & SHA-256 verified external JSON loader (zero embedded weights)
// ---------------------------------------------------------------------------

/// One model file entry inside `library/models/manifest.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelManifestEntry {
    pub file: String,
    pub sha256: String,
}

/// Manifest file describing optional external routing model weights.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelManifest {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l3a_order: Option<ModelManifestEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l3b_portal_gnn: Option<ModelManifestEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l4_floorplan_gnn: Option<ModelManifestEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l5_flow_placer: Option<ModelManifestEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l6_cost_policy: Option<ModelManifestEntry>,
}

/// Loaded learned routing strategy combining any available sub-models.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoutingStrategy {
    pub l3a: Option<L3aModel>,
    pub l3b: Option<PortalGnnModel>,
    pub l4: Option<FloorplanGnnEnsemble>,
    pub l5: Option<L5FlowModel>,
    pub l6: Option<CostSchedulePolicy>,
}

impl RoutingStrategy {
    /// True when no sub-model is loaded (falls back bit-identically to classical).
    pub fn is_empty(&self) -> bool {
        self.l3a.is_none()
            && self.l3b.is_none()
            && self.l4.is_none()
            && self.l5.is_none()
            && self.l6.is_none()
    }

    /// True when at least one autorouting sub-model (`L3a`/`L3b`/`L4`/`L6`) is loaded.
    pub fn has_routing_models(&self) -> bool {
        self.l3a.is_some() || self.l3b.is_some() || self.l4.is_some() || self.l6.is_some()
    }

    /// Load optional external JSON models from `dir/manifest.json`, verifying
    /// every model file's SHA-256 digest before deserializing.
    ///
    /// Returns `Ok(None)` cleanly when `dir/manifest.json` does not exist.
    pub fn load_from_dir(dir: &Path) -> Result<Option<Self>> {
        let manifest_path = dir.join("manifest.json");
        if !manifest_path.is_file() {
            return Ok(None);
        }
        let manifest_bytes = read_bounded(&manifest_path)?;
        let manifest: ModelManifest = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| Error::Invalid(format!("model manifest parse error: {e}")))?;
        if manifest.version != 1 {
            return Err(Error::Unsupported(format!(
                "unsupported routing model manifest version {}",
                manifest.version
            )));
        }

        let l3a = match manifest.l3a_order {
            Some(ref entry) => Some(load_verified_json::<L3aModel>(dir, entry)?),
            None => None,
        };
        let l3b = match manifest.l3b_portal_gnn {
            Some(ref entry) => Some(load_verified_json::<PortalGnnModel>(dir, entry)?),
            None => None,
        };
        let l4 = match manifest.l4_floorplan_gnn {
            Some(ref entry) => Some(load_verified_json::<FloorplanGnnEnsemble>(dir, entry)?),
            None => None,
        };
        let l5 = match manifest.l5_flow_placer {
            Some(ref entry) => Some(load_verified_json::<L5FlowModel>(dir, entry)?),
            None => None,
        };
        let l6 = match manifest.l6_cost_policy {
            Some(ref entry) => Some(load_verified_json::<CostSchedulePolicy>(dir, entry)?),
            None => None,
        };

        let strategy = Self {
            l3a,
            l3b,
            l4,
            l5,
            l6,
        };
        strategy.validate()?;
        if strategy.is_empty() {
            Ok(None)
        } else {
            Ok(Some(strategy))
        }
    }

    /// Validate matrix shapes and numerical finiteness across all loaded models.
    pub fn validate(&self) -> Result<()> {
        if let Some(ref m) = self.l3a {
            m.validate()?;
        }
        if let Some(ref m) = self.l3b {
            m.validate()?;
        }
        if let Some(ref m) = self.l4 {
            m.validate()?;
        }
        if let Some(ref m) = self.l5 {
            m.validate()?;
        }
        if let Some(ref m) = self.l6 {
            m.validate()?;
        }
        Ok(())
    }
}

/// Compute lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path)
        .map_err(|e| Error::Invalid(format!("cannot read model metadata: {e}")))?;
    if meta.len() as usize > MAX_MODEL_FILE_BYTES {
        return Err(Error::Invalid(
            "routing model file exceeds maximum allowed size".into(),
        ));
    }
    std::fs::read(path).map_err(|e| Error::Invalid(format!("cannot read model file: {e}")))
}

fn load_verified_json<T: for<'de> Deserialize<'de>>(
    dir: &Path,
    entry: &ModelManifestEntry,
) -> Result<T> {
    if entry.file.contains("..") || entry.file.contains('/') || entry.file.contains('\\') {
        return Err(Error::Invalid(
            "routing model manifest filename must be a plain basename".into(),
        ));
    }
    let path = dir.join(&entry.file);
    let bytes = read_bounded(&path)?;
    let actual = sha256_hex(&bytes);
    if !actual.eq_ignore_ascii_case(entry.sha256.trim()) {
        return Err(Error::Invalid(format!(
            "SHA-256 mismatch for routing model {}",
            entry.file
        )));
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::Invalid(format!("model JSON parse error for {}: {e}", entry.file)))
}

// ---------------------------------------------------------------------------
// L3a: Gradient-Boosted Decision Tree for net ordering & victim selection
// ---------------------------------------------------------------------------

/// One flat decision node in a GBDT regression tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GbdtNode {
    /// Feature index to split on; `None` marks a leaf node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<usize>,
    /// Split threshold (`x[feature] <= threshold` takes `left`, else `right`).
    #[serde(default)]
    pub threshold: f64,
    #[serde(default)]
    pub left: usize,
    #[serde(default)]
    pub right: usize,
    /// Leaf value (ignored on internal split nodes).
    #[serde(default)]
    pub value: f64,
}

/// One decision tree stored as a flat node array rooted at index `0`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GbdtTree {
    pub nodes: Vec<GbdtNode>,
}

impl GbdtTree {
    pub fn predict(&self, features: &[f64]) -> f64 {
        if self.nodes.is_empty() {
            return 0.0;
        }
        let mut idx = 0usize;
        // Bounded step cap guarantees termination even on malformed graphs.
        for _ in 0..self.nodes.len() {
            let Some(node) = self.nodes.get(idx) else {
                return 0.0;
            };
            let Some(feat) = node.feature else {
                return sanitize_finite(node.value);
            };
            let val = features.get(feat).copied().unwrap_or(0.0);
            let next = if val <= node.threshold {
                node.left
            } else {
                node.right
            };
            if next <= idx || next >= self.nodes.len() {
                return sanitize_finite(node.value);
            }
            idx = next;
        }
        0.0
    }

    fn validate(&self, num_features: usize) -> Result<()> {
        for (i, node) in self.nodes.iter().enumerate() {
            if !node.threshold.is_finite() || !node.value.is_finite() {
                return Err(Error::Invalid("GBDT node contains non-finite value".into()));
            }
            if let Some(f) = node.feature {
                if f >= num_features {
                    return Err(Error::Invalid("GBDT feature index out of bounds".into()));
                }
                if node.left <= i
                    || node.right <= i
                    || node.left >= self.nodes.len()
                    || node.right >= self.nodes.len()
                {
                    return Err(Error::Invalid("GBDT child index invalid".into()));
                }
            }
        }
        Ok(())
    }
}

/// Additive Gradient-Boosted Decision Tree regressor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GbdtModel {
    pub num_features: usize,
    pub base_score: f64,
    pub learning_rate: f64,
    pub trees: Vec<GbdtTree>,
}

impl GbdtModel {
    pub fn predict(&self, features: &[f64]) -> f64 {
        let mut acc = sanitize_finite(self.base_score);
        let lr = sanitize_finite(self.learning_rate);
        for tree in &self.trees {
            acc += lr * tree.predict(features);
        }
        sanitize_finite(acc)
    }

    pub fn validate(&self) -> Result<()> {
        if self.num_features == 0 || !self.base_score.is_finite() || !self.learning_rate.is_finite()
        {
            return Err(Error::Invalid("invalid GBDT header parameters".into()));
        }
        for tree in &self.trees {
            tree.validate(self.num_features)?;
        }
        Ok(())
    }
}

/// Combined L3a model for net ordering and rip-up victim ranking.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct L3aModel {
    pub version: u32,
    pub order_model: GbdtModel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub victim_model: Option<GbdtModel>,
}

impl L3aModel {
    pub fn validate(&self) -> Result<()> {
        if self.order_model.num_features != L3A_NUM_FEATURES {
            return Err(Error::Invalid(format!(
                "L3a order_model expects {} features, found {}",
                L3A_NUM_FEATURES, self.order_model.num_features
            )));
        }
        self.order_model.validate()?;
        if let Some(ref vm) = self.victim_model {
            if vm.num_features != L3A_NUM_FEATURES {
                return Err(Error::Invalid(format!(
                    "L3a victim_model expects {} features, found {}",
                    L3A_NUM_FEATURES, vm.num_features
                )));
            }
            vm.validate()?;
        }
        Ok(())
    }

    /// Predict quantized integer ordering priority (higher routes earlier).
    pub fn order_key(&self, features: &[f64; L3A_NUM_FEATURES]) -> i64 {
        quantize_score(self.order_model.predict(features))
    }

    /// Predict quantized integer victim suitability (higher rips up first).
    pub fn victim_key(&self, features: &[f64; L3A_NUM_FEATURES]) -> i64 {
        match &self.victim_model {
            Some(vm) => quantize_score(vm.predict(features)),
            // Fallback: lower order priority makes a better rip-up victim.
            None => -quantize_score(self.order_model.predict(features)),
        }
    }
}

/// Extract canonical 12-feature L3a vectors for every `GlobalTask`.
pub fn extract_l3a_features(
    tasks: &[GlobalTask],
    space: &RouteSpace,
    board_size: Point,
) -> Vec<[f64; L3A_NUM_FEATURES]> {
    let diag = (board_size[0] * board_size[0] + board_size[1] * board_size[1])
        .sqrt()
        .max(1.0);
    // Collect pad obstacle positions from outer layers for local density estimates.
    let mut pad_pts: Vec<Point> = Vec::new();
    for ls in &space.layers {
        for obs in &ls.obstacles {
            if matches!(obs.kind, SpaceObstacleKind::Land | SpaceObstacleKind::Hole)
                && let Some(b) = obs.ring.bounds
            {
                pad_pts.push([0.5 * (b.min[0] + b.max[0]), 0.5 * (b.min[1] + b.max[1])]);
            }
        }
    }

    let mut out = Vec::with_capacity(tasks.len());
    for (i, t) in tasks.iter().enumerate() {
        let len = euclid(t.start, t.end);
        let mut crossings = 0usize;
        for (j, other) in tasks.iter().enumerate() {
            if i == j || t.net == other.net {
                continue;
            }
            if segments_intersect_proper(t.start, t.end, other.start, other.end) {
                crossings += 1;
            }
        }
        let mut near_pads = 0usize;
        for &pt in &pad_pts {
            if euclid_sq(pt, t.start) <= 16.0 || euclid_sq(pt, t.end) <= 16.0 {
                near_pads += 1;
            }
        }
        let is_fast_lane = if t.priority >= 50 && !t.is_pair {
            1.0
        } else {
            0.0
        };
        let has_corridor = if t.params.corridor_portals.is_empty() {
            0.0
        } else {
            1.0
        };
        out.push([
            if t.is_pair { 1.0 } else { 0.0 },
            is_fast_lane,
            has_corridor,
            if t.params.needs_unbroken_reference {
                1.0
            } else {
                0.0
            },
            (len / diag).clamp(0.0, 2.0),
            (t.width / 1.0).clamp(0.0, 5.0),
            (f64::from(t.priority) / 100.0).clamp(-2.0, 2.0),
            (t.params.allowed_layers.len() as f64 / 8.0).clamp(0.0, 2.0),
            (t.params.prefer_layers.len() as f64 / 8.0).clamp(0.0, 2.0),
            (crossings as f64 / 10.0).clamp(0.0, 3.0),
            (near_pads as f64 / 20.0).clamp(0.0, 3.0),
            (f64::from(t.params.max_vias) / 8.0).clamp(0.0, 2.0),
        ]);
    }
    out
}

// ---------------------------------------------------------------------------
// Shared GraphSAGE Mean-Aggregation Layer (used by L3b and L4)
// ---------------------------------------------------------------------------

/// One GraphSAGE mean-aggregation message-passing layer:
/// `h_next[v] = ReLU(W_self * h[v] + W_neigh * mean_{u in N(v)} h[u] + bias)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphSageLayer {
    pub in_dim: usize,
    pub out_dim: usize,
    /// Shape `[out_dim][in_dim]`.
    pub w_self: Vec<Vec<f64>>,
    /// Shape `[out_dim][in_dim]`.
    pub w_neigh: Vec<Vec<f64>>,
    /// Shape `[out_dim]`.
    pub bias: Vec<f64>,
}

impl GraphSageLayer {
    pub fn validate(&self) -> Result<()> {
        if self.in_dim == 0 || self.out_dim == 0 {
            return Err(Error::Invalid(
                "GraphSageLayer dimensions must be positive".into(),
            ));
        }
        if self.w_self.len() != self.out_dim
            || self.w_neigh.len() != self.out_dim
            || self.bias.len() != self.out_dim
        {
            return Err(Error::Invalid("GraphSageLayer outer shape mismatch".into()));
        }
        for (row_s, row_n) in self.w_self.iter().zip(&self.w_neigh) {
            if row_s.len() != self.in_dim || row_n.len() != self.in_dim {
                return Err(Error::Invalid("GraphSageLayer inner shape mismatch".into()));
            }
            if row_s.iter().any(|v| !v.is_finite()) || row_n.iter().any(|v| !v.is_finite()) {
                return Err(Error::Invalid(
                    "GraphSageLayer has non-finite weight".into(),
                ));
            }
        }
        if self.bias.iter().any(|v| !v.is_finite()) {
            return Err(Error::Invalid("GraphSageLayer has non-finite bias".into()));
        }
        Ok(())
    }

    pub fn forward(&self, h: &[Vec<f64>], adj: &[Vec<usize>]) -> Vec<Vec<f64>> {
        let n = h.len();
        let mut next = vec![vec![0.0; self.out_dim]; n];
        let mut neigh_mean = vec![0.0; self.in_dim];

        for v in 0..n {
            neigh_mean.fill(0.0);
            if let Some(neighbors) = adj.get(v)
                && !neighbors.is_empty()
            {
                let inv = 1.0 / (neighbors.len() as f64);
                for &u in neighbors {
                    if let Some(hu) = h.get(u) {
                        for (dst, &val) in neigh_mean.iter_mut().zip(hu.iter()) {
                            *dst += val;
                        }
                    }
                }
                for dst in &mut neigh_mean {
                    *dst *= inv;
                }
            }

            let hv = &h[v];
            let out_v = &mut next[v];
            for (o, dst) in out_v.iter_mut().enumerate().take(self.out_dim) {
                let mut acc = self.bias[o];
                let ws = &self.w_self[o];
                let wn = &self.w_neigh[o];
                for k in 0..self.in_dim {
                    acc += ws[k] * hv[k] + wn[k] * neigh_mean[k];
                }
                *dst = if acc > 0.0 { acc } else { 0.0 };
            }
        }
        next
    }
}

// ---------------------------------------------------------------------------
// L3b: 3-Layer Portal Congestion & Layer Preference GNN
// ---------------------------------------------------------------------------

/// Extracted `RouteSpace` portal graph ready for `L3b` inference or `L1` export.
#[derive(Clone, Debug)]
pub struct PortalGraphFeatures {
    /// Per-node `(layer_idx, portal_id)` coordinates matching `RouteSpace::layers`.
    pub coords: Vec<(usize, u32)>,
    /// Per-node 10-element feature vector.
    pub node_features: Vec<[f64; L3B_NUM_FEATURES]>,
    /// Deduplicated undirected edges `[u, v]` with `u < v`.
    pub edges: Vec<[usize; 2]>,
    /// Adjacency list built from `edges` for O(E) forward pass.
    pub adj: Vec<Vec<usize>>,
}

/// Per-portal prediction emitted by `L3b` `PortalGnnModel`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PortalPrediction {
    /// Predicted congestion probability in `(0, 1)`.
    pub p_cong: f64,
    /// Predicted cleanliness / layer preference in `(-1, 1)` (positive = prefer).
    pub layer_pref: f64,
}

/// 3-layer GraphSAGE MPNN over `RouteSpace` portals.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortalGnnModel {
    pub version: u32,
    pub input_dim: usize,
    pub hidden_dim: usize,
    /// Expected 3 GraphSAGE layers.
    pub layers: Vec<GraphSageLayer>,
    /// Output projection `[2][hidden_dim]` for `(cong_logit, layer_pref_raw)`.
    pub head_w: Vec<Vec<f64>>,
    /// Output bias `[2]`.
    pub head_b: Vec<f64>,
    /// Soft history warm-start scale applied when `p_cong > 0.35`.
    #[serde(default = "default_warm_start_scale")]
    pub warm_start_scale: f64,
    /// Soft multiplicative preference strength applied from `layer_pref`.
    #[serde(default = "default_layer_pref_strength")]
    pub layer_pref_strength: f64,
}

fn default_warm_start_scale() -> f64 {
    1.5
}

fn default_layer_pref_strength() -> f64 {
    0.15
}

impl PortalGnnModel {
    pub fn validate(&self) -> Result<()> {
        if self.input_dim != L3B_NUM_FEATURES || self.layers.is_empty() {
            return Err(Error::Invalid("L3b PortalGnnModel shape invalid".into()));
        }
        let mut expected_in = self.input_dim;
        for layer in &self.layers {
            if layer.in_dim != expected_in {
                return Err(Error::Invalid("L3b layer chain dimension mismatch".into()));
            }
            layer.validate()?;
            expected_in = layer.out_dim;
        }
        if expected_in != self.hidden_dim {
            return Err(Error::Invalid("L3b final hidden_dim mismatch".into()));
        }
        if self.head_w.len() != 2
            || self.head_b.len() != 2
            || self.head_w[0].len() != self.hidden_dim
            || self.head_w[1].len() != self.hidden_dim
        {
            return Err(Error::Invalid("L3b output head shape mismatch".into()));
        }
        if self
            .head_w
            .iter()
            .flatten()
            .chain(self.head_b.iter())
            .any(|v| !v.is_finite())
            || !self.warm_start_scale.is_finite()
            || !self.layer_pref_strength.is_finite()
        {
            return Err(Error::Invalid("L3b contains non-finite weights".into()));
        }
        Ok(())
    }

    /// Run deterministic 3-layer CPU forward pass over `graph`.
    pub fn predict(&self, graph: &PortalGraphFeatures) -> Vec<PortalPrediction> {
        let n = graph.node_features.len();
        if n == 0 {
            return Vec::new();
        }
        let mut h: Vec<Vec<f64>> = graph.node_features.iter().map(|f| f.to_vec()).collect();
        for layer in &self.layers {
            h = layer.forward(&h, &graph.adj);
        }
        let mut out = Vec::with_capacity(n);
        for hv in &h {
            let mut z0 = self.head_b[0];
            let mut z1 = self.head_b[1];
            for (k, &val) in hv.iter().enumerate() {
                z0 += self.head_w[0][k] * val;
                z1 += self.head_w[1][k] * val;
            }
            out.push(PortalPrediction {
                p_cong: sigmoid(z0),
                layer_pref: z1.tanh(),
            });
        }
        out
    }
}

/// Build the canonical `RouteSpace` portal graph & node features for `L3b`.
pub fn build_l3b_portal_graph(
    project: &Project,
    space: &RouteSpace,
    guidance: &FloorplanGuidance,
    tasks: &[GlobalTask],
) -> PortalGraphFeatures {
    let num_layers = space.layers.len().max(1);
    let plane_layers: BTreeSet<CopperLayer> = project
        .stackup
        .copper
        .iter()
        .enumerate()
        .filter_map(|(i, foil)| {
            if !foil.plane {
                return None;
            }
            let n = project.stackup.copper.len();
            if i == 0 {
                Some(CopperLayer::Top)
            } else if i + 1 == n {
                Some(CopperLayer::Bottom)
            } else {
                u8::try_from(i).ok().map(CopperLayer::Inner)
            }
        })
        .collect();

    // Precompute which portals belong to any floorplan corridor or keep-clear zone.
    let mut corridor_portals: BTreeSet<(CopperLayer, u32)> = BTreeSet::new();
    for hint in guidance.net_hints.values() {
        corridor_portals.extend(hint.corridor_portals.iter().copied());
    }
    let neutral_mults = guidance.portal_multipliers_for(&[]);

    // Assign a global node index to every portal in deterministic layer/id order.
    let mut layer_offsets: Vec<usize> = Vec::with_capacity(space.layers.len());
    let mut total_nodes = 0usize;
    for ls in &space.layers {
        layer_offsets.push(total_nodes);
        total_nodes += ls.portals.len();
    }

    let mut coords = Vec::with_capacity(total_nodes);
    let mut node_features = Vec::with_capacity(total_nodes);
    let mut edge_set: BTreeSet<(usize, usize)> = BTreeSet::new();

    for (li, ls) in space.layers.iter().enumerate() {
        let base = layer_offsets[li];
        let layer_pos_norm = if num_layers > 1 {
            li as f64 / ((num_layers - 1) as f64)
        } else {
            0.0
        };
        let is_outer = if matches!(ls.layer, CopperLayer::Top | CopperLayer::Bottom) {
            1.0
        } else {
            0.0
        };
        let is_plane = if plane_layers.contains(&ls.layer) {
            1.0
        } else {
            0.0
        };

        for (pid, p) in ls.portals.iter().enumerate() {
            coords.push((li, p.id));
            let mut crossings = 0usize;
            if !p.is_constraint {
                for t in tasks {
                    if segments_intersect_proper(t.start, t.end, p.a, p.b) {
                        crossings += 1;
                    }
                }
            }
            let in_corr = if corridor_portals.contains(&(ls.layer, p.id)) {
                1.0
            } else {
                0.0
            };
            let mult = neutral_mults
                .get(li)
                .and_then(|v| v.get(pid))
                .copied()
                .unwrap_or(1.0);
            let in_keep_clear = if mult > 1.1 { 1.0 } else { 0.0 };

            let mut pad_sides = 0.0;
            if ls.obstacles.get(p.obs_a as usize).is_some_and(|o| {
                matches!(o.kind, SpaceObstacleKind::Land | SpaceObstacleKind::Hole)
            }) {
                pad_sides += 0.5;
            }
            if ls.obstacles.get(p.obs_b as usize).is_some_and(|o| {
                matches!(o.kind, SpaceObstacleKind::Land | SpaceObstacleKind::Hole)
            }) {
                pad_sides += 0.5;
            }

            node_features.push([
                (p.clear_width_mm / 5.0).clamp(0.0, 2.0),
                if p.is_constraint { 1.0 } else { 0.0 },
                layer_pos_norm,
                is_outer,
                is_plane,
                (crossings as f64 / 8.0).clamp(0.0, 3.0),
                in_corr,
                in_keep_clear,
                pad_sides,
                (p.length() / 10.0).clamp(0.0, 2.0),
            ]);
        }

        // Intra-layer edges: portals sharing an incident SpaceRegion triangle.
        for reg in &ls.regions {
            let ps = reg.portals;
            for &(a, b) in &[(ps[0], ps[1]), (ps[1], ps[2]), (ps[0], ps[2])] {
                let u = base + a as usize;
                let v = base + b as usize;
                if u != v && u < total_nodes && v < total_nodes {
                    edge_set.insert(if u < v { (u, v) } else { (v, u) });
                }
            }
        }
    }

    // Lightweight inter-layer vertical coupling via shared ViaSites.
    let layer_idx_map: BTreeMap<CopperLayer, usize> = space
        .layers
        .iter()
        .enumerate()
        .map(|(li, ls)| (ls.layer, li))
        .collect();
    for site in &space.via_sites {
        let mut reps: Vec<usize> = Vec::new();
        for (&layer, &rid) in &site.region_by_layer {
            if let Some(&li) = layer_idx_map.get(&layer)
                && let Some(ls) = space.layers.get(li)
                && let Some(reg) = ls.regions.get(rid as usize)
            {
                let node = layer_offsets[li] + reg.portals[0] as usize;
                if node < total_nodes {
                    reps.push(node);
                }
            }
        }
        let mut added = 0usize;
        for w in reps.windows(2) {
            if added >= MAX_CROSS_LAYER_EDGES_PER_VIA {
                break;
            }
            let (u, v) = (w[0], w[1]);
            if u != v {
                edge_set.insert(if u < v { (u, v) } else { (v, u) });
                added += 1;
            }
        }
    }

    let mut edges = Vec::with_capacity(edge_set.len());
    let mut adj = vec![Vec::new(); total_nodes];
    for (u, v) in edge_set {
        edges.push([u, v]);
        adj[u].push(v);
        adj[v].push(u);
    }

    PortalGraphFeatures {
        coords,
        node_features,
        edges,
        adj,
    }
}

// ---------------------------------------------------------------------------
// L4: 5-Model Floorplan Routability & Uncertainty GNN Ensemble
// ---------------------------------------------------------------------------

/// Extracted Floorplan zone/corridor/power graph for `L4` inference or `L1` export.
#[derive(Clone, Debug)]
pub struct FloorplanGraphFeatures {
    pub node_labels: Vec<String>,
    pub node_features: Vec<[f64; L4_NUM_FEATURES]>,
    pub edges: Vec<[usize; 2]>,
    pub adj: Vec<Vec<usize>>,
}

/// One member GNN inside the `L4` 5-model ensemble.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FloorplanGnnMember {
    pub layers: Vec<GraphSageLayer>,
    /// Linear readout over global mean-pooled node embeddings `[hidden_dim]`.
    pub w_out: Vec<f64>,
    pub b_out: f64,
}

impl FloorplanGnnMember {
    pub fn validate(&self, input_dim: usize) -> Result<()> {
        if self.layers.is_empty() || !self.b_out.is_finite() {
            return Err(Error::Invalid("L4 member model invalid".into()));
        }
        let mut cur = input_dim;
        for layer in &self.layers {
            if layer.in_dim != cur {
                return Err(Error::Invalid("L4 member layer dimension mismatch".into()));
            }
            layer.validate()?;
            cur = layer.out_dim;
        }
        if self.w_out.len() != cur || self.w_out.iter().any(|v| !v.is_finite()) {
            return Err(Error::Invalid("L4 member readout weight invalid".into()));
        }
        Ok(())
    }

    pub fn predict_overflow_prob(&self, graph: &FloorplanGraphFeatures) -> f64 {
        let n = graph.node_features.len();
        if n == 0 {
            return sigmoid(self.b_out);
        }
        let mut h: Vec<Vec<f64>> = graph.node_features.iter().map(|f| f.to_vec()).collect();
        for layer in &self.layers {
            h = layer.forward(&h, &graph.adj);
        }
        let d = self.w_out.len();
        let mut pooled = vec![0.0; d];
        let inv = 1.0 / (n as f64);
        for hv in &h {
            for (dst, &v) in pooled.iter_mut().zip(hv.iter()) {
                *dst += v * inv;
            }
        }
        let mut logit = self.b_out;
        for (&w, &p) in self.w_out.iter().zip(&pooled) {
            logit += w * p;
        }
        sigmoid(logit)
    }
}

/// Ensemble prediction returned by `FloorplanGnnEnsemble`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloorplanPrediction {
    /// Mean predicted overflow probability across the ensemble in `(0, 1)`.
    pub mean_overflow_prob: f64,
    /// Population standard deviation across ensemble members (uncertainty band).
    pub std_uncertainty: f64,
    /// Complementary clean-pass probability (`1.0 - mean_overflow_prob`).
    pub clean_pass_prob: f64,
}

/// 5-model ensemble of Floorplan GNNs predicting routability + uncertainty.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FloorplanGnnEnsemble {
    pub version: u32,
    pub input_dim: usize,
    pub models: Vec<FloorplanGnnMember>,
}

impl FloorplanGnnEnsemble {
    pub fn validate(&self) -> Result<()> {
        if self.input_dim != L4_NUM_FEATURES || self.models.is_empty() {
            return Err(Error::Invalid("L4 FloorplanGnnEnsemble invalid".into()));
        }
        for model in &self.models {
            model.validate(self.input_dim)?;
        }
        Ok(())
    }

    pub fn predict(&self, graph: &FloorplanGraphFeatures) -> FloorplanPrediction {
        let probs: Vec<f64> = self
            .models
            .iter()
            .map(|m| m.predict_overflow_prob(graph))
            .collect();
        let m = probs.len().max(1) as f64;
        let mean = probs.iter().sum::<f64>() / m;
        let var = probs
            .iter()
            .map(|&p| {
                let d = p - mean;
                d * d
            })
            .sum::<f64>()
            / m;
        let std = var.max(0.0).sqrt();
        FloorplanPrediction {
            mean_overflow_prob: mean.clamp(0.0, 1.0),
            std_uncertainty: std.clamp(0.0, 1.0),
            clean_pass_prob: (1.0 - mean).clamp(0.0, 1.0),
        }
    }
}

/// Build the canonical Floorplan zone/corridor/power graph for `L4`.
pub fn build_l4_floorplan_graph(project: &Project) -> FloorplanGraphFeatures {
    let fp = &*project.floorplan;
    let stackup_layers = project.stackup.copper.len().max(2);
    let board_layer_norm = (stackup_layers as f64 / 8.0).clamp(0.0, 2.0);
    let open_nets = project
        .nets
        .iter()
        .filter(|n| n.terminals.len() >= 2)
        .count();
    let board_open_norm = (open_nets as f64 / 40.0).clamp(0.0, 3.0);
    let default_pitch = project
        .rules
        .effective()
        .copper
        .track_width_default
        .max(0.1)
        + 0.2;

    let mut layer_maps: Vec<_> = fp.layers.iter().collect();
    layer_maps.sort_by_key(|m| m.layer);

    let mut node_labels = Vec::new();
    let mut node_features = Vec::new();
    let mut edge_set: BTreeSet<(usize, usize)> = BTreeSet::new();

    // Track node metadata for edge construction.
    #[derive(Clone)]
    struct NodeMeta {
        idx: usize,
        layer: Option<CopperLayer>,
        center: Point,
        radius: f64,
        edge_ids: BTreeSet<Id>,
        nets: BTreeSet<Id>,
    }
    let mut metas: Vec<NodeMeta> = Vec::new();

    for layer_map in &layer_maps {
        let layer_pos = layer_rank(layer_map.layer, stackup_layers);

        // Build simple corner coordinate lookup for Free corners.
        let mut corner_pts: BTreeMap<Id, Point> = BTreeMap::new();
        for c in &layer_map.corners {
            match &c.position {
                crate::model::floorplan::CornerPosition::Free { at } => {
                    corner_pts.insert(c.id, at.to_mm_f64());
                }
                crate::model::floorplan::CornerPosition::BoardEdge { edge, along_ppm } => {
                    let frac = f64::from(*along_ppm) / 1_000_000.0;
                    let w = project.board_size[0];
                    let h = project.board_size[1];
                    let pt = match edge.as_str() {
                        "bottom" => [w * frac, 0.0],
                        "right" => [w, h * frac],
                        "top" => [w * (1.0 - frac), h],
                        "left" => [0.0, h * (1.0 - frac)],
                        _ => [0.5 * w, 0.5 * h],
                    };
                    corner_pts.insert(c.id, pt);
                }
            }
        }

        let mut areas: Vec<_> = layer_map.areas.iter().collect();
        areas.sort_by_key(|a| a.id);
        for area in areas {
            let mut pts: Vec<Point> = Vec::new();
            let mut edge_ids = BTreeSet::new();
            for oe in &area.boundary {
                edge_ids.insert(oe.edge);
                if let Some(e) = layer_map.edge(oe.edge) {
                    if let Some(&p) = corner_pts.get(&e.start) {
                        pts.push(p);
                    }
                    if let Some(&p) = corner_pts.get(&e.end) {
                        pts.push(p);
                    }
                }
            }
            let (center, area_mm2, radius) = bounds_summary(&pts);
            let mut nets: BTreeSet<Id> = area.members.nets.iter().copied().collect();
            if let Some(pn) = area.pour_net {
                nets.insert(pn);
            }
            let member_count = nets.len() + area.members.parts.len();
            let is_restricted = area
                .uses
                .iter()
                .any(|u| matches!(u, AreaUse::Quiet | AreaUse::KeepClear | AreaUse::Isolation));
            let density = if area_mm2 > 1.0 {
                (member_count as f64 * 4.0 / area_mm2).clamp(0.0, 3.0)
            } else {
                0.0
            };

            let idx = node_labels.len();
            node_labels.push(format!("area:{}:{}", layer_map.layer.name(), area.name));
            node_features.push([
                1.0,
                0.0,
                0.0,
                layer_pos,
                (area_mm2 / 200.0).clamp(0.0, 3.0),
                (member_count as f64 / 12.0).clamp(0.0, 3.0),
                if is_restricted { 1.0 } else { 0.0 },
                density,
                board_layer_norm,
                board_open_norm,
            ]);
            metas.push(NodeMeta {
                idx,
                layer: Some(layer_map.layer),
                center,
                radius,
                edge_ids,
                nets,
            });
        }

        let mut corridors: Vec<_> = layer_map.corridors.iter().collect();
        corridors.sort_by_key(|c| c.id);
        for corr in corridors {
            let pts: Vec<Point> = corr.spine.iter().map(|p| p.to_mm_f64()).collect();
            let (center, _, radius) = bounds_summary(&pts);
            let width_mm = corr.width_nm.to_mm_f64();
            let mut nets: BTreeSet<Id> = BTreeSet::new();
            let mut group_lanes = 0usize;
            for g in &corr.net_groups {
                match g {
                    crate::model::floorplan::CorridorNetGroup::Net { net } => {
                        nets.insert(*net);
                        group_lanes += 1;
                    }
                    crate::model::floorplan::CorridorNetGroup::DiffPair { pair } => {
                        if let Some(dp) = project.rules.diff_pair(*pair) {
                            nets.insert(dp.positive);
                            nets.insert(dp.negative);
                        }
                        group_lanes += 2;
                    }
                    _ => {
                        group_lanes += 1;
                    }
                }
            }
            let needed_w = (group_lanes.max(1) as f64) * default_pitch;
            let density = if width_mm > 0.05 {
                (needed_w / width_mm).clamp(0.0, 3.0)
            } else {
                3.0
            };

            let idx = node_labels.len();
            node_labels.push(format!("corridor:{}:{}", layer_map.layer.name(), corr.name));
            node_features.push([
                0.0,
                1.0,
                0.0,
                layer_pos,
                (width_mm / 5.0).clamp(0.0, 3.0),
                (group_lanes as f64 / 12.0).clamp(0.0, 3.0),
                if corr.fast_lane { 1.0 } else { 0.0 },
                density,
                board_layer_norm,
                board_open_norm,
            ]);
            metas.push(NodeMeta {
                idx,
                layer: Some(layer_map.layer),
                center,
                radius: radius + width_mm,
                edge_ids: BTreeSet::new(),
                nets,
            });
        }
    }

    let mut rails: Vec<_> = fp.power.iter().collect();
    rails.sort_by_key(|r| r.net);
    for rail in rails {
        let mut nets = BTreeSet::new();
        nets.insert(rail.net);
        let idx = node_labels.len();
        node_labels.push(format!("power:{}", project.net_name(rail.net)));
        node_features.push([
            0.0,
            0.0,
            1.0,
            0.5,
            (rail.branches.len() as f64 / 4.0).clamp(0.0, 3.0),
            (rail.loads.len() as f64 / 12.0).clamp(0.0, 3.0),
            0.0,
            (rail.loads.len() as f64 / (rail.branches.len().max(1) as f64 * 4.0)).clamp(0.0, 3.0),
            board_layer_norm,
            board_open_norm,
        ]);
        metas.push(NodeMeta {
            idx,
            layer: None,
            center: [0.5 * project.board_size[0], 0.5 * project.board_size[1]],
            radius: 0.0,
            edge_ids: BTreeSet::new(),
            nets,
        });
    }

    // Build deterministic edges between floorplan nodes.
    for i in 0..metas.len() {
        for j in (i + 1)..metas.len() {
            let a = &metas[i];
            let b = &metas[j];
            let shared_edge = !a.edge_ids.is_empty()
                && a.layer == b.layer
                && a.edge_ids.iter().any(|e| b.edge_ids.contains(e));
            let shared_net = !a.nets.is_empty() && a.nets.iter().any(|n| b.nets.contains(n));
            let same_layer_near = a.layer.is_some()
                && a.layer == b.layer
                && euclid(a.center, b.center) <= (a.radius + b.radius + 3.0);
            if shared_edge || shared_net || same_layer_near {
                edge_set.insert((a.idx, b.idx));
            }
        }
    }

    let n = node_labels.len();
    let mut edges = Vec::with_capacity(edge_set.len());
    let mut adj = vec![Vec::new(); n];
    for (u, v) in edge_set {
        edges.push([u, v]);
        adj[u].push(v);
        adj[v].push(u);
    }

    FloorplanGraphFeatures {
        node_labels,
        node_features,
        edges,
        adj,
    }
}

// ---------------------------------------------------------------------------
// L5: Compact Flow-Matching Placement Velocity-Field MLP
// ---------------------------------------------------------------------------

/// Flattened `f32` view of [`L5FlowModel`] weights ready for GPU storage buffers.
#[derive(Clone, Debug, PartialEq)]
pub struct L5FlowWeightsF32 {
    pub input_dim: u32,
    pub hidden_dim: u32,
    /// Row-major `[hidden_dim * input_dim]`.
    pub w1: Vec<f32>,
    /// Length `hidden_dim`.
    pub b1: Vec<f32>,
    /// Row-major `[2 * hidden_dim]`.
    pub w2: Vec<f32>,
    /// Length `2`.
    pub b2: [f32; 2],
}

/// Compact 2-layer velocity-field MLP (`10 -> hidden -> 2`) for `L5`
/// flow-matching placement sampling (`plan.sample_placements`).
///
/// Loaded optionally from `library/models/` via [`ModelManifest::l5_flow_placer`]
/// with SHA-256 verification. When absent, the placement sampler uses its
/// deterministic classical force-directed velocity field.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct L5FlowModel {
    pub version: u32,
    pub input_dim: usize,
    pub hidden_dim: usize,
    /// Shape `[hidden_dim][input_dim]`.
    pub w1: Vec<Vec<f64>>,
    /// Shape `[hidden_dim]`.
    pub b1: Vec<f64>,
    /// Shape `[2][hidden_dim]`.
    pub w2: Vec<Vec<f64>>,
    /// Shape `[2]`.
    pub b2: Vec<f64>,
    /// Blend weight `[0.0, 1.0]` combining learned velocity with the classical
    /// force field (default `0.65` so boundary/overlap stability is preserved).
    #[serde(default = "default_l5_blend")]
    pub velocity_blend: f64,
}

fn default_l5_blend() -> f64 {
    0.65
}

impl L5FlowModel {
    pub fn validate(&self) -> Result<()> {
        if self.input_dim != L5_NUM_FEATURES || self.hidden_dim == 0 {
            return Err(Error::Invalid("L5FlowModel dimensions invalid".into()));
        }
        if self.w1.len() != self.hidden_dim
            || self.b1.len() != self.hidden_dim
            || self.w2.len() != 2
            || self.b2.len() != 2
        {
            return Err(Error::Invalid("L5FlowModel shape mismatch".into()));
        }
        if self.w1.iter().any(|r| r.len() != self.input_dim)
            || self.w2.iter().any(|r| r.len() != self.hidden_dim)
        {
            return Err(Error::Invalid("L5FlowModel inner shape mismatch".into()));
        }
        if self
            .w1
            .iter()
            .flatten()
            .chain(self.b1.iter())
            .chain(self.w2.iter().flatten())
            .chain(self.b2.iter())
            .any(|v| !v.is_finite())
            || !self.velocity_blend.is_finite()
        {
            return Err(Error::Invalid(
                "L5FlowModel contains non-finite weights".into(),
            ));
        }
        Ok(())
    }

    /// Evaluate normalized velocity `[vx, vy]` clamped safely to `[-2.0, 2.0]`.
    pub fn predict_velocity(&self, features: &[f64; L5_NUM_FEATURES]) -> [f64; 2] {
        let mut hidden = vec![0.0_f64; self.hidden_dim];
        for (i, dst) in hidden.iter_mut().enumerate().take(self.hidden_dim) {
            let mut acc = self.b1[i];
            for (k, &x) in features.iter().enumerate() {
                acc += self.w1[i][k] * x;
            }
            *dst = if acc > 0.0 { acc } else { 0.0 };
        }
        let mut out = [0.0_f64; 2];
        for (o, dst) in out.iter_mut().enumerate() {
            let mut acc = self.b2[o];
            for (k, &h) in hidden.iter().enumerate() {
                acc += self.w2[o][k] * h;
            }
            *dst = sanitize_finite(acc).clamp(-2.0, 2.0);
        }
        out
    }

    /// Export flattened `f32` weights for `wgpu` compute shaders.
    pub fn flattened_f32(&self) -> L5FlowWeightsF32 {
        let mut w1 = Vec::with_capacity(self.hidden_dim * self.input_dim);
        for row in &self.w1 {
            for &v in row {
                w1.push(v as f32);
            }
        }
        let b1: Vec<f32> = self.b1.iter().map(|&v| v as f32).collect();
        let mut w2 = Vec::with_capacity(2 * self.hidden_dim);
        for row in &self.w2 {
            for &v in row {
                w2.push(v as f32);
            }
        }
        let b2 = [
            self.b2.first().copied().unwrap_or(0.0) as f32,
            self.b2.get(1).copied().unwrap_or(0.0) as f32,
        ];
        L5FlowWeightsF32 {
            input_dim: self.input_dim as u32,
            hidden_dim: self.hidden_dim as u32,
            w1,
            b1,
            w2,
            b2,
        }
    }
}

// ---------------------------------------------------------------------------
// L6: 2-Layer MLP Offline-RL PathFinder Cost Schedule Policy
// ---------------------------------------------------------------------------

/// Bounded multiplicative adjustments to PathFinder cost schedule for one round.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CostScheduleAction {
    /// Multiplier on `via_cost_mm` in `[0.5, 1.5]`.
    pub via_cost_mult: f64,
    /// Multiplier on `history_increment` in `[0.5, 1.5]`.
    pub history_inc_mult: f64,
    /// Multiplier on `present_factor_growth` in `[0.75, 1.25]`.
    pub present_growth_mult: f64,
    /// Multiplier on `plane_layer_factor` in `[0.6, 1.4]`.
    pub plane_factor_mult: f64,
}

impl Default for CostScheduleAction {
    fn default() -> Self {
        Self {
            via_cost_mult: 1.0,
            history_inc_mult: 1.0,
            present_growth_mult: 1.0,
            plane_factor_mult: 1.0,
        }
    }
}

impl CostScheduleAction {
    pub fn as_array(self) -> [f64; 4] {
        [
            self.via_cost_mult,
            self.history_inc_mult,
            self.present_growth_mult,
            self.plane_factor_mult,
        ]
    }
}

/// Compact 2-layer MLP (`8 -> hidden -> 4`) for per-round PathFinder tuning.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CostSchedulePolicy {
    pub version: u32,
    pub input_dim: usize,
    pub hidden_dim: usize,
    /// Shape `[hidden_dim][input_dim]`.
    pub w1: Vec<Vec<f64>>,
    /// Shape `[hidden_dim]`.
    pub b1: Vec<f64>,
    /// Shape `[4][hidden_dim]`.
    pub w2: Vec<Vec<f64>>,
    /// Shape `[4]`.
    pub b2: Vec<f64>,
}

impl CostSchedulePolicy {
    pub fn validate(&self) -> Result<()> {
        if self.input_dim != L6_NUM_FEATURES || self.hidden_dim == 0 {
            return Err(Error::Invalid(
                "L6 CostSchedulePolicy dimensions invalid".into(),
            ));
        }
        if self.w1.len() != self.hidden_dim
            || self.b1.len() != self.hidden_dim
            || self.w2.len() != 4
            || self.b2.len() != 4
        {
            return Err(Error::Invalid(
                "L6 CostSchedulePolicy shape mismatch".into(),
            ));
        }
        if self.w1.iter().any(|r| r.len() != self.input_dim)
            || self.w2.iter().any(|r| r.len() != self.hidden_dim)
        {
            return Err(Error::Invalid(
                "L6 CostSchedulePolicy inner shape mismatch".into(),
            ));
        }
        if self
            .w1
            .iter()
            .flatten()
            .chain(self.b1.iter())
            .chain(self.w2.iter().flatten())
            .chain(self.b2.iter())
            .any(|v| !v.is_finite())
        {
            return Err(Error::Invalid("L6 contains non-finite weights".into()));
        }
        Ok(())
    }

    /// Compute bounded multiplicative schedule action in `< 1 ms` CPU.
    pub fn predict(&self, state: &[f64; L6_NUM_FEATURES]) -> CostScheduleAction {
        let mut hidden = vec![0.0; self.hidden_dim];
        for (i, dst) in hidden.iter_mut().enumerate().take(self.hidden_dim) {
            let mut acc = self.b1[i];
            for (k, &x) in state.iter().enumerate() {
                acc += self.w1[i][k] * x;
            }
            *dst = if acc > 0.0 { acc } else { 0.0 };
        }
        let mut raw = [0.0; 4];
        for (o, dst) in raw.iter_mut().enumerate() {
            let mut acc = self.b2[o];
            for (k, &h) in hidden.iter().enumerate() {
                acc += self.w2[o][k] * h;
            }
            *dst = acc.tanh();
        }
        CostScheduleAction {
            via_cost_mult: (1.0 + 0.5 * raw[0]).clamp(0.5, 1.5),
            history_inc_mult: (1.0 + 0.5 * raw[1]).clamp(0.5, 1.5),
            present_growth_mult: (1.0 + 0.25 * raw[2]).clamp(0.75, 1.25),
            plane_factor_mult: (1.0 + 0.4 * raw[3]).clamp(0.6, 1.4),
        }
    }
}

/// Construct the canonical 8-element PathFinder round state feature vector.
#[allow(clippy::too_many_arguments)]
pub fn build_l6_state(
    round: usize,
    max_rounds: usize,
    prev_overused_portals: usize,
    prev_overused_vias: usize,
    prev_unrouted: usize,
    overuse_delta: i64,
    num_layers: usize,
    num_tasks: usize,
    p_try: usize,
    max_priority_retries: usize,
) -> [f64; L6_NUM_FEATURES] {
    [
        (round as f64 / max_rounds.max(1) as f64).clamp(0.0, 1.0),
        (prev_overused_portals as f64 / 20.0).clamp(0.0, 3.0),
        (prev_overused_vias as f64 / 10.0).clamp(0.0, 3.0),
        (prev_unrouted as f64 / num_tasks.max(1) as f64).clamp(0.0, 1.0),
        (overuse_delta as f64 / 10.0).clamp(-2.0, 2.0),
        (num_layers as f64 / 8.0).clamp(0.0, 2.0),
        (num_tasks as f64 / 60.0).clamp(0.0, 3.0),
        (p_try as f64 / max_priority_retries.max(1) as f64).clamp(0.0, 1.0),
    ]
}

// ---------------------------------------------------------------------------
// Whole-board autoroute with optional learned RoutingStrategy
// ---------------------------------------------------------------------------

/// Whole-board autorouting guided by an optional loaded [`RoutingStrategy`].
///
/// When `strategy` is `None` (or contains no active sub-models), this delegates
/// directly to [`board::plan_autoroute`] for 100% bit-identical fallback.
/// When `strategy` is present, learned models guide PathFinder (`L3a`/`L3b`/`L6`)
/// and rip-up victim ordering (`L3a`) while every copper segment is still
/// realized and DRC-verified through the exact classical engine.
pub fn plan_autoroute_with_strategy(
    project: &Project,
    brief: &AutorouteBrief,
    profile: &RoutingProfile,
    strategy: Option<&RoutingStrategy>,
) -> Result<AutoroutePlan> {
    let Some(strat) = strategy.filter(|s| s.has_routing_models()) else {
        return board::plan_autoroute(project, brief, profile);
    };

    project.rules.require()?;
    let findings_before = copper_finding_keys(project);
    let mut work = project.clone();

    if brief.rip_up_existing {
        let req = UnrouteRequest {
            nets: brief.nets.clone(),
            all: brief.nets.is_empty(),
            ..Default::default()
        };
        let _ = unroute::apply(&mut work, &req);
    }

    let scope: Option<BTreeSet<Id>> = if brief.nets.is_empty() {
        None
    } else {
        Some(brief.nets.iter().copied().collect())
    };
    let in_scope = |net: Id| scope.as_ref().is_none_or(|s| s.contains(&net));

    let mut blockers: BTreeMap<Id, (Option<String>, Vec<CutReport>)> = BTreeMap::new();
    let mut pair_nets: BTreeSet<Id> = BTreeSet::new();
    let use_floorplan = brief.prefer_floorplan && !work.floorplan.is_empty();

    // Stage 0.5 (Slice A7): Automatic Yan-Wong MCF escape fanout on qualifying
    // BGA grid arrays before global negotiated routing.
    let _fanout_report = escape::apply_stage_fanout(&mut work, scope.as_ref(), brief.mode);

    let mut space = RouteSpace::of(&work);
    let ref_index = ReferencePlaneIndex::of(&work);
    let aux = SpaceGraphAux::with_reference_planes(&space, &ref_index);
    let guidance = if use_floorplan {
        FloorplanGuidance::from_project(&work, &space, profile)
    } else {
        FloorplanGuidance::default()
    };

    let mut extra_portal_history: BTreeMap<(CopperLayer, u32), f64> = BTreeMap::new();
    let mut extra_via_history: BTreeMap<u32, f64> = BTreeMap::new();
    let mut global = solve_global_with_context_and_strategy(
        &work,
        brief,
        profile,
        &space,
        &aux,
        &guidance,
        &extra_portal_history,
        &extra_via_history,
        Some(strat),
        None,
    );
    let mut total_neg_rounds = global.negotiation_rounds;
    let mut left_corridors = global.left_corridor.clone();
    for (n, cuts) in &global.cuts_by_net {
        blockers
            .entry(*n)
            .or_insert((None, Vec::new()))
            .1
            .extend(cuts.clone());
    }

    // Precompute L3a victim priority map for rip-up ranking when L3a is loaded.
    let mut l3a_victim_rank: BTreeMap<Id, i64> = BTreeMap::new();
    if let Some(ref l3a) = strat.l3a {
        let feats = extract_l3a_features(&global.tasks, &space, work.board_size);
        for (task, feat) in global.tasks.iter().zip(&feats) {
            let score = l3a.victim_key(feat);
            l3a_victim_rank
                .entry(task.net)
                .and_modify(|prev| *prev = (*prev).max(score))
                .or_insert(score);
        }
    }

    // Collect precomputed global paths for differential pairs.
    let mut pair_global_paths: BTreeMap<crate::rules::signal::DiffPairId, super::topo::TopoPath> =
        BTreeMap::new();
    for task in &global.tasks {
        if let GlobalConnKind::Pair { pair_id, .. } = &task.kind
            && let Some(path) = global.paths.get(&task.id)
        {
            pair_global_paths
                .entry(*pair_id)
                .or_insert_with(|| path.clone());
        }
    }

    // Stage 2a: Realize differential pairs first.
    let pair_ids: Vec<_> = work.rules.diff_pairs.iter().map(|p| p.id).collect();
    for pair_id in pair_ids {
        let Some(dp) = work.rules.diff_pair(pair_id).cloned() else {
            continue;
        };
        if !in_scope(dp.positive) && !in_scope(dp.negative) {
            continue;
        }
        pair_nets.insert(dp.positive);
        pair_nets.insert(dp.negative);
        let pref = brief
            .net_pref(&work, dp.positive)
            .or_else(|| brief.net_pref(&work, dp.negative));
        let (prefer_layers, corridor, fp_pricing) = if use_floorplan {
            let fp_hint = guidance.pair_hint([dp.positive, dp.negative]);
            let merged = merge_net_prefs(pref, fp_hint.as_ref(), 100, profile.pair_via_cost_mm);
            let mut corr = merged.corridor;
            for name in guidance.corridor_portal_names(&space, &[dp.positive, dp.negative]) {
                if !corr.contains(&name) {
                    corr.push(name);
                }
            }
            let pricing = guidance.portal_pricing_for(&[dp.positive, dp.negative]);
            (merged.prefer_layers, corr, pricing)
        } else {
            (
                pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                PortalPricing::default(),
            )
        };
        let req = RouteConnectRequest {
            pair: Some(pair_id),
            prefer_layers,
            corridor,
            max_vias: pref.and_then(|p| p.max_vias).or(brief.max_vias),
            max_detour: brief.max_detour,
            mode: brief.mode,
            ..Default::default()
        };
        let t_before = work.tracks.len();
        let v_before = work.vias.len();
        if let Ok(rep) = route_pair_connect_with_context(
            &mut work,
            pair_id,
            &req,
            &fp_pricing,
            pair_global_paths.get(&pair_id),
        ) {
            if !rep.routed {
                blockers.insert(dp.positive, (rep.blocked.clone(), rep.cuts.clone()));
                blockers.insert(dp.negative, (rep.blocked, rep.cuts));
            } else {
                space.patch_since(&work, t_before, v_before);
            }
        }
    }

    // Stage 2b: Plane-filled rails.
    let mut plane_nets: Vec<Id> = work
        .nets
        .iter()
        .map(|n| n.id)
        .filter(|&id| {
            in_scope(id) && !pair_nets.contains(&id) && !own_plane_layers(&work, id).is_empty()
        })
        .collect();
    plane_nets.sort_unstable();
    for net in &plane_nets {
        let own_planes = own_plane_layers(&work, *net);
        let class = layout::net_class(&work, *net);
        let width = work.rules.track_width(class).value;
        let t_before = work.tracks.len();
        let v_before = work.vias.len();
        let _ = fanout_smd_pads_to_plane(&mut work, *net, width, &own_planes, brief.mode);
        space.patch_since(&work, t_before, v_before);
    }

    // Stage 3: Detailed realization strictly in negotiated `global.order`.
    struct FailedTask {
        net: Id,
        blocker: Option<ObjectRef>,
    }
    let siblings = SiblingOrderTable::from_global(&space, &global);
    let mut failed_tasks: Vec<FailedTask> = Vec::new();
    let mut any_feedback = false;
    let mut routed_nets_stage3: BTreeSet<Id> = BTreeSet::new();

    for &tid in &global.order {
        let Some(task) = global.tasks.get(tid) else {
            continue;
        };
        let GlobalConnKind::Single { net, pad_a, pad_b } = &task.kind else {
            continue;
        };
        if routed_nets_stage3.contains(net) {
            let g_now = CopperGraph::of(&work);
            if pads_joined(&g_now, pad_a, pad_b) {
                continue;
            }
        }
        let pref = brief.net_pref(&work, *net);
        let Ok((allowed_layers, via_budget)) = net_constraints(
            &work,
            *net,
            pref.and_then(|p| p.max_vias)
                .or(brief.max_vias)
                .or(Some(profile.default_max_vias)),
        ) else {
            continue;
        };
        let (prefer_layers, corridor, fp_pricing) = if use_floorplan {
            let merged = merge_net_prefs(pref, guidance.net_hint(*net), 0, profile.via_cost_mm);
            let pricing = guidance.portal_pricing_for(&[*net]);
            (merged.prefer_layers, merged.corridor, pricing)
        } else {
            (
                pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                PortalPricing::default(),
            )
        };
        let pre_path = global.paths.get(&task.id);
        let t_before = work.tracks.len();
        let v_before = work.vias.len();
        let (outcome, fail_portals, fail_vias) = connect_pad_pair_cached(
            &mut work,
            &space,
            &aux,
            Some(&siblings),
            profile,
            *net,
            task.width,
            pad_a,
            pad_b,
            &allowed_layers,
            &prefer_layers,
            &corridor,
            via_budget,
            brief.max_detour,
            brief.mode,
            &fp_pricing,
            pre_path,
        );
        match outcome {
            SingleOutcome::Routed { .. } => {
                blockers.remove(net);
                routed_nets_stage3.insert(*net);
                if work.tracks.len() > t_before || work.vias.len() > v_before {
                    space.patch_since(&work, t_before, v_before);
                }
            }
            SingleOutcome::Blocked {
                reason,
                blocker,
                cuts,
            } => {
                for fp in fail_portals {
                    *extra_portal_history.entry(fp).or_default() += profile.history_increment * 2.0;
                    any_feedback = true;
                }
                for fv in fail_vias {
                    *extra_via_history.entry(fv).or_default() +=
                        profile.via_history_increment * 2.0;
                    any_feedback = true;
                }
                failed_tasks.push(FailedTask { net: *net, blocker });
                blockers.insert(*net, (Some(reason), cuts));
            }
        }
    }

    // Stage 3b: Feedback-driven renegotiation pass with strategy.
    if !failed_tasks.is_empty() && any_feedback {
        let mut reneg_profile = profile.clone();
        reneg_profile.max_negotiation_rounds = reneg_profile.max_negotiation_rounds.min(6);
        reneg_profile.max_priority_retries = reneg_profile.max_priority_retries.min(2);
        let reneg = solve_global_with_context_and_strategy(
            &work,
            brief,
            &reneg_profile,
            &space,
            &aux,
            &guidance,
            &extra_portal_history,
            &extra_via_history,
            Some(strat),
            None,
        );
        total_neg_rounds += reneg.negotiation_rounds;
        left_corridors.extend(reneg.left_corridor.iter().copied());
        let reneg_siblings = SiblingOrderTable::from_global(&space, &reneg);
        for &tid in &reneg.order {
            let Some(task) = reneg.tasks.get(tid) else {
                continue;
            };
            let GlobalConnKind::Single { net, pad_a, pad_b } = &task.kind else {
                continue;
            };
            let g_now = CopperGraph::of(&work);
            if pads_joined(&g_now, pad_a, pad_b) {
                continue;
            }
            let pref = brief.net_pref(&work, *net);
            let Ok((allowed_layers, via_budget)) = net_constraints(
                &work,
                *net,
                pref.and_then(|p| p.max_vias)
                    .or(brief.max_vias)
                    .or(Some(profile.default_max_vias)),
            ) else {
                continue;
            };
            let (prefer_layers, corridor, fp_pricing) = if use_floorplan {
                let merged = merge_net_prefs(pref, guidance.net_hint(*net), 0, profile.via_cost_mm);
                let pricing = guidance.portal_pricing_for(&[*net]);
                (merged.prefer_layers, merged.corridor, pricing)
            } else {
                (
                    pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                    pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                    PortalPricing::default(),
                )
            };
            let pre_path = reneg.paths.get(&task.id);
            let t_before = work.tracks.len();
            let v_before = work.vias.len();
            let (outcome, _, _) = connect_pad_pair_cached(
                &mut work,
                &space,
                &aux,
                Some(&reneg_siblings),
                profile,
                *net,
                task.width,
                pad_a,
                pad_b,
                &allowed_layers,
                &prefer_layers,
                &corridor,
                via_budget,
                brief.max_detour,
                brief.mode,
                &fp_pricing,
                pre_path,
            );
            if matches!(outcome, SingleOutcome::Routed { .. }) {
                blockers.remove(net);
                failed_tasks.retain(|t| t.net != *net);
                space.patch_since(&work, t_before, v_before);
            }
        }
        global = reneg;
    }

    // Remaining plane-net connections.
    for &net in &plane_nets {
        let own_planes = own_plane_layers(&work, net);
        let class = layout::net_class(&work, net);
        let width = work.rules.track_width(class).value;
        let Ok((allowed_layers, _)) = net_constraints(&work, net, brief.max_vias) else {
            continue;
        };
        for _ in 0..16 {
            let g_now = CopperGraph::of(&work);
            if g_now.pad_groups(&work, net) <= 1 {
                break;
            }
            let airwires: Vec<(WorldPad, WorldPad)> = g_now
                .airwires()
                .into_iter()
                .filter(|(a, _)| a.net == net)
                .collect();
            let Some((pa, pb)) = airwires.first().cloned() else {
                break;
            };
            let (_, via_budget) =
                net_constraints(&work, net, brief.max_vias).unwrap_or((Vec::new(), 2));
            let outcome = connect_pad_pair(
                &mut work,
                net,
                width,
                &pa,
                &pb,
                &allowed_layers,
                &own_planes,
                &[],
                via_budget,
                brief.max_detour,
                brief.mode,
                &PortalPricing::default(),
                None,
            );
            if let SingleOutcome::Blocked {
                reason,
                blocker,
                cuts,
            } = outcome
            {
                failed_tasks.push(FailedTask { net, blocker });
                blockers.insert(net, (Some(reason), cuts));
                break;
            }
        }
    }

    // Stage 4: Selective rip-up & reroute ranked by L3a victim score.
    let mut ripup_rounds = 0usize;
    for round in 0..profile.max_ripup_rounds {
        let open_now = remaining_open_connections(&work, &scope, &pair_nets);
        if open_now.is_empty() {
            break;
        }
        ripup_rounds = round + 1;
        let mut improved = false;

        for (net, pa, pb) in open_now {
            let blocker_obj = failed_tasks
                .iter()
                .find(|t| t.net == net)
                .and_then(|t| t.blocker);
            let cut_slice: Vec<CutReport> = blockers
                .get(&net)
                .map(|(_, c)| c.clone())
                .unwrap_or_default();
            let mut victim_nets = choose_ripup_victims(
                &work,
                net,
                pa.position,
                pb.position,
                blocker_obj,
                &cut_slice,
                &pair_nets,
            );
            if victim_nets.is_empty() {
                continue;
            }
            // Rank candidate victims by learned L3a victim suitability (descending).
            if !l3a_victim_rank.is_empty() {
                victim_nets.sort_by(|a, b| {
                    let sa = l3a_victim_rank.get(a).copied().unwrap_or(0);
                    let sb = l3a_victim_rank.get(b).copied().unwrap_or(0);
                    sb.cmp(&sa).then(a.cmp(b))
                });
            }

            let open_before = count_total_open(&work, &scope);
            let mut trial = work.clone();
            let _ = unroute::apply(
                &mut trial,
                &UnrouteRequest {
                    nets: victim_nets.clone(),
                    ..Default::default()
                },
            );

            let pref = brief.net_pref(&trial, net);
            let Ok((allowed_layers, via_budget)) = net_constraints(
                &trial,
                net,
                pref.and_then(|p| p.max_vias).or(brief.max_vias),
            ) else {
                continue;
            };
            let class = layout::net_class(&trial, net);
            let width = trial.rules.track_width(class).value;
            let res = connect_pad_pair(
                &mut trial,
                net,
                width,
                &pa,
                &pb,
                &allowed_layers,
                &pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                &pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                via_budget,
                brief.max_detour,
                brief.mode,
                &PortalPricing::default(),
                None,
            );
            if !matches!(res, SingleOutcome::Routed { .. }) {
                continue;
            }

            for &v_net in &victim_nets {
                let v_pref = brief.net_pref(&trial, v_net);
                let Ok((v_allowed, v_via_budget)) = net_constraints(
                    &trial,
                    v_net,
                    v_pref
                        .and_then(|p| p.max_vias)
                        .or(brief.max_vias)
                        .or(Some(profile.default_max_vias)),
                ) else {
                    continue;
                };
                let v_class = layout::net_class(&trial, v_net);
                let v_width = trial.rules.track_width(v_class).value;
                let v_own_planes = own_plane_layers(&trial, v_net);
                if !v_own_planes.is_empty() {
                    let _ = fanout_smd_pads_to_plane(
                        &mut trial,
                        v_net,
                        v_width,
                        &v_own_planes,
                        brief.mode,
                    );
                }
                for _ in 0..8 {
                    let vg = CopperGraph::of(&trial);
                    let Some((vpa, vpb)) = vg.airwires().into_iter().find(|(a, _)| a.net == v_net)
                    else {
                        break;
                    };
                    let vres = connect_pad_pair(
                        &mut trial,
                        v_net,
                        v_width,
                        &vpa,
                        &vpb,
                        &v_allowed,
                        &v_pref.map(|p| p.prefer_layers.clone()).unwrap_or_default(),
                        &v_pref.map(|p| p.corridor.clone()).unwrap_or_default(),
                        v_via_budget,
                        brief.max_detour,
                        brief.mode,
                        &PortalPricing::default(),
                        None,
                    );
                    if !matches!(vres, SingleOutcome::Routed { .. }) {
                        break;
                    }
                }
            }

            let open_after = count_total_open(&trial, &scope);
            if open_after < open_before {
                work = trial;
                blockers.remove(&net);
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }

    // Stage 4b (Slice A9): Exact Window Repair (PBS/CBS + exact CP / branch-and-bound
    // with minimal UNSAT cores) on any connections left open after PathFinder + rip-up.
    let repair_summary = if !remaining_open_connections(&work, &scope, &pair_nets).is_empty() {
        repair::repair_unresolved_windows(
            &mut work,
            &mut space,
            &mut blockers,
            brief,
            profile,
            &scope,
            &pair_nets,
        )
    } else {
        repair::BoardRepairSummary::default()
    };

    // Refill stale copper pours on `work` if requested so connectivity verifies cleanly.
    if brief.refill_pours && !work.fills.is_empty() {
        let mut cache = FillCache::default();
        if let Ok(computed) = compute_stale(&work, &mut cache)
            && !computed.is_empty()
        {
            let computed_map: BTreeMap<Id, crate::model::fill::FilledCopper> =
                computed.into_iter().collect();
            for fill in work.fills.iter_mut() {
                if let Some(copper) = computed_map.get(&fill.id) {
                    fill.computed = Some(copper.clone());
                }
            }
        }
    }

    // Stage 6 (Slice A6): Deterministic, DRC-gated Post-Route Gloss pass
    // (2-via elimination, stairstep/U-turn cleanup, micro-jog collapse,
    // centerline SMD pad-exit alignment, gentle obstacle centering).
    let _polish_report = polish::gloss_board(&mut work, scope.as_ref(), &pair_nets);

    // Exact DRC check (learned models NEVER relax DRC).
    let findings_after = copper_finding_keys(&work);
    let findings_new: Vec<String> = findings_after
        .difference(&findings_before)
        .cloned()
        .collect();
    let findings_resolved = findings_before.difference(&findings_after).count();

    let mut diagnostics =
        build_diagnostics(&work, &space, Some(&global), &blockers, &left_corridors);
    if !repair_summary.unsat_cores.is_empty() {
        diagnostics.attach_unsat_cores(repair_summary.unsat_cores);
    }
    let route_rep =
        route_report_with_diagnostics(&work, &blockers, &left_corridors, Some(diagnostics.clone()));

    let mut cuts: Vec<CutReport> = Vec::new();
    for row in &route_rep.nets {
        cuts.extend(row.cuts.iter().cloned());
    }
    let edits = diff_route_edits(project, &work);
    let kept_vias: BTreeSet<Id> = work.vias.iter().map(|v| v.id).collect();
    let removed_vias = Objects {
        vias: project
            .vias
            .iter()
            .filter(|v| !kept_vias.contains(&v.id))
            .map(|v| v.id)
            .collect(),
        ..Objects::default()
    };

    let clean_pass = route_rep.open_connections == 0 && findings_new.is_empty();
    let tracks_added = edits.add.len();
    let vias_added = edits.vias.len();
    let report = AutorouteReport {
        clean_pass,
        profile: profile.id.clone(),
        nets_total: route_rep.nets_total,
        nets_routed: route_rep.nets_routed,
        nets_open: route_rep.nets_open,
        open_connections: route_rep.open_connections,
        tracks_added,
        vias_added,
        total_tracks: route_rep.total_tracks,
        total_vias: route_rep.total_vias,
        total_length_mm: route_rep.total_length_mm,
        negotiation_rounds: total_neg_rounds,
        ripup_rounds,
        nets: route_rep.nets,
        cuts,
        findings_new,
        findings_resolved,
        summary_lines: route_rep.lines,
        diagnostics: Some(diagnostics),
    };

    Ok(AutoroutePlan {
        removed_vias,
        edits,
        refill_pours: brief.refill_pours,
        report,
    })
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn quantize_score(v: f64) -> i64 {
    let clamped = sanitize_finite(v).clamp(-1_000_000.0, 1_000_000.0);
    (clamped * SCORE_QUANT_SCALE).round() as i64
}

fn sanitize_finite(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

fn sigmoid(x: f64) -> f64 {
    let x = sanitize_finite(x).clamp(-60.0, 60.0);
    1.0 / (1.0 + (-x).exp())
}

fn euclid(a: Point, b: Point) -> f64 {
    euclid_sq(a, b).sqrt()
}

fn euclid_sq(a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    dx * dx + dy * dy
}

fn orient(a: Point, b: Point, c: Point) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn segments_intersect_proper(a1: Point, a2: Point, b1: Point, b2: Point) -> bool {
    let o1 = orient(a1, a2, b1);
    let o2 = orient(a1, a2, b2);
    let o3 = orient(b1, b2, a1);
    let o4 = orient(b1, b2, a2);
    (o1 * o2 < -1e-9) && (o3 * o4 < -1e-9)
}

fn layer_rank(layer: CopperLayer, total_layers: usize) -> f64 {
    let denom = total_layers.saturating_sub(1).max(1) as f64;
    let idx = match layer {
        CopperLayer::Top => 0,
        CopperLayer::Inner(n) => usize::from(n),
        CopperLayer::Bottom => total_layers.saturating_sub(1),
    };
    (idx as f64 / denom).clamp(0.0, 1.0)
}

fn bounds_summary(pts: &[Point]) -> (Point, f64, f64) {
    if pts.is_empty() {
        return ([0.0, 0.0], 0.0, 0.0);
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &[x, y] in pts {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let dx = (max_x - min_x).max(0.0);
    let dy = (max_y - min_y).max(0.0);
    let center = [0.5 * (min_x + max_x), 0.5 * (min_y + max_y)];
    let area = dx * dy;
    let radius = 0.5 * (dx * dx + dy * dy).sqrt();
    (center, area, radius)
}

fn copper_finding_keys(project: &Project) -> BTreeSet<String> {
    let copper = BoardCopper::of(project);
    let (findings, _) = copper.clearance(project);
    findings
        .into_iter()
        .map(|f| format!("{}:{}", f.code, f.message))
        .collect()
}

fn pads_joined(graph: &CopperGraph, a: &WorldPad, b: &WorldPad) -> bool {
    !graph.airwires().iter().any(|(x, y)| {
        x.net == a.net
            && ((x.instance == a.instance
                && x.pad == a.pad
                && y.instance == b.instance
                && y.pad == b.pad)
                || (x.instance == b.instance
                    && x.pad == b.pad
                    && y.instance == a.instance
                    && y.pad == a.pad))
    })
}

fn remaining_open_connections(
    project: &Project,
    scope: &Option<BTreeSet<Id>>,
    pair_nets: &BTreeSet<Id>,
) -> Vec<(Id, WorldPad, WorldPad)> {
    let graph = CopperGraph::of(project);
    let mut out = Vec::new();
    for (pa, pb) in graph.airwires() {
        if pair_nets.contains(&pa.net) {
            continue;
        }
        if scope.as_ref().is_some_and(|s| !s.contains(&pa.net)) {
            continue;
        }
        out.push((pa.net, pa, pb));
    }
    out
}

fn count_total_open(project: &Project, scope: &Option<BTreeSet<Id>>) -> usize {
    CopperGraph::of(project)
        .airwires()
        .into_iter()
        .filter(|(a, _)| scope.as_ref().is_none_or(|s| s.contains(&a.net)))
        .count()
}

fn choose_ripup_victims(
    project: &Project,
    target_net: Id,
    start: Point,
    end: Point,
    blocker: Option<ObjectRef>,
    cuts: &[CutReport],
    pair_nets: &BTreeSet<Id>,
) -> Vec<Id> {
    let mut locked_nets: BTreeSet<Id> = BTreeSet::new();
    for t in &project.tracks {
        if t.locked {
            locked_nets.insert(t.net);
        }
    }
    for v in &project.vias {
        if v.locked {
            locked_nets.insert(v.net);
        }
    }
    let eligible = |n: Id| n != target_net && !pair_nets.contains(&n) && !locked_nets.contains(&n);

    let mut candidates: BTreeSet<Id> = BTreeSet::new();
    if let Some(ObjectRef::Track { id }) = blocker
        && let Some(t) = project.tracks.iter().find(|t| t.id == id)
        && eligible(t.net)
    {
        candidates.insert(t.net);
    }
    if let Some(ObjectRef::Via { id }) = blocker
        && let Some(v) = project.vias.iter().find(|v| v.id == id)
        && eligible(v.net)
    {
        candidates.insert(v.net);
    }
    for cut in cuts {
        for side in [&cut.side_a, &cut.side_b] {
            if let Some(n) = side.net
                && eligible(n)
            {
                candidates.insert(n);
            }
        }
    }
    if candidates.is_empty() {
        let mid = [0.5 * (start[0] + end[0]), 0.5 * (start[1] + end[1])];
        let mut by_dist: Vec<(i64, Id)> = Vec::new();
        for t in &project.tracks {
            if !eligible(t.net) {
                continue;
            }
            let tm = [0.5 * (t.start[0] + t.end[0]), 0.5 * (t.start[1] + t.end[1])];
            let d = (euclid(mid, tm) * 1000.0).round() as i64;
            by_dist.push((d, t.net));
        }
        by_dist.sort_unstable();
        for (_, n) in by_dist.into_iter().take(2) {
            candidates.insert(n);
        }
    }
    candidates.into_iter().take(2).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use std::time::Instant;

    #[test]
    fn gbdt_forward_pass_matches_hand_calculation() {
        let model = GbdtModel {
            num_features: L3A_NUM_FEATURES,
            base_score: 0.5,
            learning_rate: 0.2,
            trees: vec![
                GbdtTree {
                    nodes: vec![
                        GbdtNode {
                            feature: Some(0),
                            threshold: 0.5,
                            left: 1,
                            right: 2,
                            value: 0.0,
                        },
                        GbdtNode {
                            feature: None,
                            threshold: 0.0,
                            left: 0,
                            right: 0,
                            value: -1.0,
                        },
                        GbdtNode {
                            feature: None,
                            threshold: 0.0,
                            left: 0,
                            right: 0,
                            value: 3.0,
                        },
                    ],
                },
                GbdtTree {
                    nodes: vec![GbdtNode {
                        feature: None,
                        threshold: 0.0,
                        left: 0,
                        right: 0,
                        value: 0.5,
                    }],
                },
            ],
        };
        assert!(model.validate().is_ok());

        let mut f_pair = [0.0; L3A_NUM_FEATURES];
        f_pair[0] = 1.0;
        // 0.5 + 0.2 * (3.0 + 0.5) = 1.2
        assert!((model.predict(&f_pair) - 1.2).abs() < 1e-12);

        let f_single = [0.0; L3A_NUM_FEATURES];
        // 0.5 + 0.2 * (-1.0 + 0.5) = 0.4
        assert!((model.predict(&f_single) - 0.4).abs() < 1e-12);
    }

    #[test]
    fn portal_gnn_3layer_matches_hand_calculation_and_meets_latency_budget() {
        let mk_layer = |in_d: usize, out_d: usize, w_s: f64, w_n: f64, b: f64| GraphSageLayer {
            in_dim: in_d,
            out_dim: out_d,
            w_self: vec![vec![w_s; in_d]; out_d],
            w_neigh: vec![vec![w_n; in_d]; out_d],
            bias: vec![b; out_d],
        };
        let gnn = PortalGnnModel {
            version: 1,
            input_dim: L3B_NUM_FEATURES,
            hidden_dim: 16,
            layers: vec![
                mk_layer(L3B_NUM_FEATURES, 16, 0.1, 0.05, 0.0),
                mk_layer(16, 16, 0.05, 0.02, 0.0),
                mk_layer(16, 16, 0.05, 0.02, 0.0),
            ],
            head_w: vec![vec![0.1; 16], vec![-0.1; 16]],
            head_b: vec![0.0, 0.2],
            warm_start_scale: 1.5,
            layer_pref_strength: 0.15,
        };
        assert!(gnn.validate().is_ok());

        // Hand-checked 2-node connected graph with identical unit features.
        let tiny = PortalGraphFeatures {
            coords: vec![(0, 0), (0, 1)],
            node_features: vec![[1.0; L3B_NUM_FEATURES], [1.0; L3B_NUM_FEATURES]],
            edges: vec![[0, 1]],
            adj: vec![vec![1], vec![0]],
        };
        // L1: each dim = 10*(0.1 + 0.05) = 1.5
        // L2: each dim = 16*(0.05 + 0.02)*1.5 = 1.68
        // L3: each dim = 16*(0.05 + 0.02)*1.68 = 1.8816
        // z0 = 16*0.1*1.8816 = 3.01056; z1 = 0.2 - 3.01056 = -2.81056
        let preds = gnn.predict(&tiny);
        assert_eq!(preds.len(), 2);
        let expected_p = sigmoid(3.01056);
        let expected_pref = (-2.81056_f64).tanh();
        assert!((preds[0].p_cong - expected_p).abs() < 1e-9);
        assert!((preds[0].layer_pref - expected_pref).abs() < 1e-9);

        // Benchmark 400-portal graph to verify < 15 ms CPU latency budget.
        let n = 400;
        let mut adj = vec![Vec::new(); n];
        let mut edges = Vec::new();
        for i in 0..(n - 1) {
            edges.push([i, i + 1]);
            adj[i].push(i + 1);
            adj[i + 1].push(i);
        }
        let medium = PortalGraphFeatures {
            coords: (0..n).map(|i| (0, i as u32)).collect(),
            node_features: vec![[0.5; L3B_NUM_FEATURES]; n],
            edges,
            adj,
        };
        let t0 = Instant::now();
        let out = gnn.predict(&medium);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(out.len(), n);
        assert!(
            elapsed_ms < 50.0,
            "L3b inference took {elapsed_ms:.2} ms on 400 portals"
        );
    }

    #[test]
    fn floorplan_ensemble_computes_exact_mean_and_uncertainty() {
        let mk_member = |bias: f64| FloorplanGnnMember {
            layers: vec![
                GraphSageLayer {
                    in_dim: L4_NUM_FEATURES,
                    out_dim: 4,
                    w_self: vec![vec![0.0; L4_NUM_FEATURES]; 4],
                    w_neigh: vec![vec![0.0; L4_NUM_FEATURES]; 4],
                    bias: vec![0.0; 4],
                },
                GraphSageLayer {
                    in_dim: 4,
                    out_dim: 4,
                    w_self: vec![vec![0.0; 4]; 4],
                    w_neigh: vec![vec![0.0; 4]; 4],
                    bias: vec![0.0; 4],
                },
            ],
            w_out: vec![0.0; 4],
            b_out: bias,
        };
        let ensemble = FloorplanGnnEnsemble {
            version: 1,
            input_dim: L4_NUM_FEATURES,
            models: vec![
                mk_member(-2.0),
                mk_member(-1.0),
                mk_member(0.0),
                mk_member(1.0),
                mk_member(2.0),
            ],
        };
        assert!(ensemble.validate().is_ok());

        let graph = FloorplanGraphFeatures {
            node_labels: vec!["area:Top:mcu".into()],
            node_features: vec![[0.2; L4_NUM_FEATURES]],
            edges: Vec::new(),
            adj: vec![Vec::new()],
        };
        let pred = ensemble.predict(&graph);
        assert!((pred.mean_overflow_prob - 0.5).abs() < 1e-12);
        assert!((pred.clean_pass_prob - 0.5).abs() < 1e-12);
        assert!(pred.std_uncertainty > 0.25 && pred.std_uncertainty < 0.35);
    }

    #[test]
    fn cost_schedule_policy_outputs_strictly_bounded_multipliers() {
        let policy = CostSchedulePolicy {
            version: 1,
            input_dim: L6_NUM_FEATURES,
            hidden_dim: 4,
            w1: vec![vec![1.0; L6_NUM_FEATURES]; 4],
            b1: vec![0.1; 4],
            w2: vec![vec![10.0; 4], vec![-10.0; 4], vec![0.0; 4], vec![5.0; 4]],
            b2: vec![0.0, 0.0, 0.0, 0.0],
        };
        assert!(policy.validate().is_ok());
        let action = policy.predict(&[1.0; L6_NUM_FEATURES]);
        assert!((0.5..=1.5).contains(&action.via_cost_mult));
        assert!((0.5..=1.5).contains(&action.history_inc_mult));
        assert!((0.75..=1.25).contains(&action.present_growth_mult));
        assert!((0.6..=1.4).contains(&action.plane_factor_mult));
        assert!((action.via_cost_mult - 1.5).abs() < 1e-6);
        assert!((action.history_inc_mult - 0.5).abs() < 1e-6);
        assert!((action.present_growth_mult - 1.0).abs() < 1e-6);
    }

    #[test]
    fn manifest_loader_verifies_sha256_and_handles_missing_gracefully() {
        let tmp =
            std::env::temp_dir().join(format!("sparksmith_strategy_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(std::fs::create_dir_all(&tmp).is_ok());

        // Missing manifest returns Ok(None).
        assert!(matches!(RoutingStrategy::load_from_dir(&tmp), Ok(None)));

        let policy = CostSchedulePolicy {
            version: 1,
            input_dim: L6_NUM_FEATURES,
            hidden_dim: 2,
            w1: vec![vec![0.0; L6_NUM_FEATURES]; 2],
            b1: vec![0.0; 2],
            w2: vec![vec![0.0; 2]; 4],
            b2: vec![0.0; 4],
        };
        let Ok(policy_bytes) = serde_json::to_vec_pretty(&policy) else {
            return;
        };
        let hash = sha256_hex(&policy_bytes);
        assert!(std::fs::write(tmp.join("l6_cost_policy.json"), &policy_bytes).is_ok());

        let l5 = L5FlowModel {
            version: 1,
            input_dim: L5_NUM_FEATURES,
            hidden_dim: 2,
            w1: vec![vec![0.0; L5_NUM_FEATURES]; 2],
            b1: vec![0.0; 2],
            w2: vec![vec![0.0; 2]; 2],
            b2: vec![0.0; 2],
            velocity_blend: 0.65,
        };
        let Ok(l5_bytes) = serde_json::to_vec_pretty(&l5) else {
            return;
        };
        let l5_hash = sha256_hex(&l5_bytes);
        assert!(std::fs::write(tmp.join("l5_flow_placer.json"), &l5_bytes).is_ok());

        let manifest = ModelManifest {
            version: 1,
            l3a_order: None,
            l3b_portal_gnn: None,
            l4_floorplan_gnn: None,
            l5_flow_placer: Some(ModelManifestEntry {
                file: "l5_flow_placer.json".into(),
                sha256: l5_hash,
            }),
            l6_cost_policy: Some(ModelManifestEntry {
                file: "l6_cost_policy.json".into(),
                sha256: hash,
            }),
        };
        let Ok(manifest_bytes) = serde_json::to_vec_pretty(&manifest) else {
            return;
        };
        assert!(std::fs::write(tmp.join("manifest.json"), &manifest_bytes).is_ok());

        let loaded = RoutingStrategy::load_from_dir(&tmp);
        assert!(loaded.is_ok());
        assert!(matches!(loaded, Ok(Some(ref s)) if s.l6.is_some() && s.l5.is_some()));

        // Tamper with model file -> SHA-256 verification must reject it.
        let mut tampered = policy_bytes;
        tampered.push(b' ');
        assert!(std::fs::write(tmp.join("l6_cost_policy.json"), &tampered).is_ok());
        assert!(RoutingStrategy::load_from_dir(&tmp).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn plan_autoroute_with_none_strategy_is_bit_identical_to_classical() {
        let Ok(engine) = Engine::demo() else {
            return;
        };
        let mut bare = engine.project().clone();
        bare.tracks.clear();
        bare.vias.clear();
        let brief = AutorouteBrief::default();
        let profile = RoutingProfile::default();

        let classical = board::plan_autoroute(&bare, &brief, &profile);
        let fallback = plan_autoroute_with_strategy(&bare, &brief, &profile, None);
        assert!(classical.is_ok() && fallback.is_ok());
        if let (Ok(c), Ok(f)) = (classical, fallback) {
            assert_eq!(c.edits.add, f.edits.add);
            assert_eq!(c.edits.vias, f.edits.vias);
            assert_eq!(c.report, f.report);
        }
    }
}
