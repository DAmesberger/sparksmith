//! [`HotSwapPriorBackend`]: the [`PortalPriorBackend`] the autorouter calls.
//!
//! - Reads a model folder (`model.json`, its weights file, optional
//!   `prior-tuning.json`) at run time; nothing about the model is compiled in.
//! - Hot reload: every prediction compares the files' sizes and modification
//!   times with the loaded ones and reloads when any changed (or when the
//!   requested precision changed), so a new checkpoint takes effect on the
//!   next autoroute without a restart.
//! - GPU only: runs on the application's `wgpu` device and queue, or opens
//!   its own headless adapter (CLI, xtask). Without a usable GPU adapter it
//!   predicts nothing and the autorouter routes classically; it never falls
//!   back to the CPU (the CPU reference exists in unit tests only).
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use sparksmith_core::ids::Id;
use sparksmith_core::layout::autoroute::prior::{DIR_SCALE, OCC_SCALE};
use sparksmith_core::layout::autoroute::{
    NetPortalPrior, PortalPriorBackend, PriorBatch, PriorField, PriorLayer, PriorPrecision,
    PriorTuningConfig,
};
use sparksmith_core::layout::route_space::RouteSpace;
use sparksmith_core::model::Project;

use crate::adapter;
use crate::engine::gpu::{GpuBackend, GpuOptions, Precision};
use crate::engine::{InferError, Model, NetPrior, PriorOptions, TensorInferBackend, board_prior};
use crate::raster::Prepared;
use crate::tuning;

/// Largest field cells per net handed to the router; larger regions are
/// averaged down by an integer factor.
pub const MAX_NET_FIELD_CELLS: usize = 1 << 18;
/// Nets predicted per inference call (cancellation is checked between calls).
const NETS_PER_CALL: usize = 16;

/// Where the backend gets its GPU from.
#[derive(Clone)]
pub enum DeviceSource {
    /// The application's device and queue (shared with its renderer).
    Shared {
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
    },
    /// Open a headless adapter on first use.
    Headless,
}

/// Size and modification time of each file a loaded model came from.
type Stamp = Vec<(PathBuf, Option<(u64, SystemTime)>)>;

#[allow(clippy::large_enum_variant)]
enum Engine {
    Gpu(GpuBackend),
    #[cfg(test)]
    Cpu(crate::engine::cpu::CpuBackend),
}

impl Engine {
    fn as_dyn(&self) -> &dyn TensorInferBackend {
        match self {
            Engine::Gpu(g) => g,
            #[cfg(test)]
            Engine::Cpu(c) => c,
        }
    }
}

struct Loaded {
    stamp: Stamp,
    precision: PriorPrecision,
    engine: Engine,
    tag: String,
}

#[derive(Default)]
struct State {
    loaded: Option<Loaded>,
    /// Headless device opened once and reused across reloads.
    device: Option<(wgpu::Device, wgpu::Queue, String)>,
    /// Last load or device error, for status lines.
    error: Option<String>,
    /// Number of (re)loads so far.
    loads: usize,
}

/// A model folder, hot-reloaded, evaluated on the GPU.
pub struct HotSwapPriorBackend {
    dir: PathBuf,
    source: DeviceSource,
    state: Mutex<State>,
    #[cfg(test)]
    cpu: bool,
}

/// The default model folder: `$SPARKROUTE_PRIOR_DIR`, else
/// `$XDG_CONFIG_HOME/sparksmith/models/routing-prior` (or
/// `~/.config/sparksmith/models/routing-prior`).
pub fn default_model_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("SPARKROUTE_PRIOR_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(d));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|d| !d.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(
        config
            .join("sparksmith")
            .join("models")
            .join("routing-prior"),
    )
}

/// Resolve a `prior_model` value: `"none"` (or empty) → `None`; `"auto"` →
/// [`default_model_dir`] when it holds a `model.json`; anything else is a
/// folder (or a `model.json` path) used as given.
pub fn resolve_model_dir(spec: &str) -> Option<PathBuf> {
    let s = spec.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("off") {
        return None;
    }
    if s.eq_ignore_ascii_case("auto") {
        return default_model_dir().filter(|d| d.join("model.json").is_file());
    }
    let p = PathBuf::from(s);
    if p.is_file() {
        p.parent().map(Path::to_path_buf)
    } else {
        Some(p)
    }
}

fn file_stamp(p: &Path) -> Option<(u64, SystemTime)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.len(), m.modified().ok()?))
}

fn weights_name(dir: &Path) -> String {
    std::fs::read(dir.join("model.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| {
            v.pointer("/weights/file")
                .and_then(|f| f.as_str())
                .map(str::to_owned)
        })
        .filter(|f| !f.contains('/') && !f.contains('\\') && !f.starts_with('.'))
        .unwrap_or_else(|| "model.safetensors".into())
}

fn stamp_of(dir: &Path) -> Stamp {
    [
        dir.join("model.json"),
        dir.join(weights_name(dir)),
        dir.join(tuning::TUNING_FILE),
    ]
    .into_iter()
    .map(|p| {
        let s = file_stamp(&p);
        (p, s)
    })
    .collect()
}

impl HotSwapPriorBackend {
    /// A backend for the model folder `dir` on `source`. Nothing is loaded
    /// until the first prediction.
    pub fn new(dir: impl Into<PathBuf>, source: DeviceSource) -> Self {
        Self {
            dir: dir.into(),
            source,
            state: Mutex::new(State::default()),
            #[cfg(test)]
            cpu: false,
        }
    }

    /// Run on the application's device and queue.
    pub fn with_shared_device(
        dir: impl Into<PathBuf>,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
    ) -> Self {
        Self::new(dir, DeviceSource::Shared { device, queue })
    }

    /// Open a headless adapter on first use.
    pub fn headless(dir: impl Into<PathBuf>) -> Self {
        Self::new(dir, DeviceSource::Headless)
    }

    /// The CPU reference instead of the GPU (unit tests only).
    #[cfg(test)]
    pub(crate) fn cpu_for_tests(dir: impl Into<PathBuf>) -> Self {
        let mut b = Self::new(dir, DeviceSource::Headless);
        b.cpu = true;
        b
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The last load or device error, if the model is not usable.
    pub fn error(&self) -> Option<String> {
        self.state.lock().ok().and_then(|s| s.error.clone())
    }

    /// How many times the model has been (re)loaded.
    pub fn loads(&self) -> usize {
        self.state.lock().map_or(0, |s| s.loads)
    }

    /// The folder's own tuning (`model.json` `routing` section, overlaid by
    /// `prior-tuning.json`), read fresh from disk.
    pub fn folder_tuning(&self) -> PriorTuningConfig {
        tuning::folder_tuning(&self.dir)
    }

    /// Load (or reload) the model if the files or precision changed.
    fn ensure_loaded(&self, state: &mut State, precision: PriorPrecision) -> Result<(), String> {
        let stamp = stamp_of(&self.dir);
        if let Some(l) = &state.loaded
            && l.stamp == stamp
            && l.precision == precision
        {
            return Ok(());
        }
        state.loaded = None;
        let model =
            Arc::new(Model::load(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?);
        let (engine, device_desc) = self.engine(state, Arc::clone(&model), precision)?;
        let m = &model.manifest;
        let a = &m.architecture;
        let tag = format!(
            "{device_desc}; contract {} {}/{}/{}; {}px @ {} mm; base {} mults {:?}; {}",
            m.contract_version,
            a.in_ch,
            a.ctx_in,
            a.cond_in,
            m.input.tile_px,
            m.input.pitch_mm,
            a.base,
            a.mults,
            m.weights.sha256.get(..12).unwrap_or(&m.weights.sha256),
        );
        state.loaded = Some(Loaded {
            stamp,
            precision,
            engine,
            tag,
        });
        state.loads += 1;
        state.error = None;
        Ok(())
    }

    fn engine(
        &self,
        state: &mut State,
        model: Arc<Model>,
        precision: PriorPrecision,
    ) -> Result<(Engine, String), String> {
        #[cfg(test)]
        if self.cpu {
            return Ok((
                Engine::Cpu(crate::engine::cpu::CpuBackend::new(model)),
                "cpu reference".into(),
            ));
        }
        let want = match precision {
            PriorPrecision::F16 => Precision::Auto,
            PriorPrecision::F32 => Precision::F32,
        };
        let opts = GpuOptions {
            precision: want,
            ..GpuOptions::default()
        };
        let (device, queue, desc) = match &self.source {
            DeviceSource::Shared { device, queue } => {
                ((**device).clone(), (**queue).clone(), "app GPU".to_owned())
            }
            DeviceSource::Headless => {
                if state.device.is_none() {
                    let d = crate::engine::gpu::open_device(true).map_err(|e| e.to_string())?;
                    state.device = Some(d);
                }
                let Some((d, q, desc)) = &state.device else {
                    return Err("no GPU adapter".into());
                };
                (d.clone(), q.clone(), desc.clone())
            }
        };
        let gpu = GpuBackend::new(model, device, queue, opts).map_err(|e| e.to_string())?;
        let desc = format!("{desc} {}", if gpu.is_f16() { "f16" } else { "f32" });
        Ok((Engine::Gpu(gpu), desc))
    }

    fn run(
        &self,
        project: &Project,
        nets: &[Id],
        tuning: &PriorTuningConfig,
        cancel: Option<&AtomicBool>,
    ) -> Result<PriorBatch, String> {
        let t0 = Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| "prior backend lock poisoned".to_owned())?;
        if let Err(e) = self.ensure_loaded(&mut state, tuning.precision) {
            state.error = Some(e.clone());
            return Err(e);
        }
        let Some(loaded) = state.loaded.as_ref() else {
            return Err("no model loaded".into());
        };
        let Some(adapted) = adapter::board_of(project) else {
            return Ok(PriorBatch {
                priors: Vec::new(),
                backend: loaded.tag.clone(),
                infer_ms: 0.0,
            });
        };
        let prepared = Prepared::new(adapted.board);
        let names: Vec<(Id, String)> = nets
            .iter()
            .filter_map(|id| {
                let i = *adapted.net_index.get(id)?;
                (prepared.net_pads(i).len() >= 2).then(|| {
                    prepared
                        .board
                        .nets
                        .get(i as usize)
                        .map(|n| (*id, n.name.clone()))
                })?
            })
            .collect();
        let opts = PriorOptions {
            overlap: tuning.overlap,
            margin_mm: tuning.margin_mm,
            seed: 0,
            render_ahead: 4,
        };
        let backend = loaded.engine.as_dyn();
        let mut priors = Vec::new();
        for chunk in names.chunks(NETS_PER_CALL) {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break;
            }
            let refs: Vec<&str> = chunk.iter().map(|(_, n)| n.as_str()).collect();
            let out = match board_prior(backend, &prepared, &refs, &opts) {
                Ok(v) => v.into_iter().map(Ok).collect::<Vec<_>>(),
                // One bad net must not cost the others their prior.
                Err(_) => refs
                    .iter()
                    .map(|n| {
                        board_prior(backend, &prepared, &[n], &opts)
                            .and_then(|mut v| v.pop().ok_or(InferError::BadNet((*n).to_owned())))
                    })
                    .collect(),
            };
            for ((id, _), np) in chunk.iter().zip(out) {
                if let Ok(np) = np
                    && let Some(field) = to_field(&np, &adapted.slot_layer)
                {
                    priors.push(NetPortalPrior { net: *id, field });
                }
            }
        }
        Ok(PriorBatch {
            priors,
            backend: loaded.tag.clone(),
            infer_ms: t0.elapsed().as_secs_f64() * 1e3,
        })
    }
}

fn q_occ(v: f32) -> u16 {
    let x = (f64::from(v).clamp(0.0, 1.0) * OCC_SCALE).round();
    if x.is_finite() { x as u16 } else { 0 }
}

fn q_dir(v: f32) -> i16 {
    let x = (f64::from(v).clamp(-1.0, 1.0) * DIR_SCALE).round();
    if x.is_finite() { x as i16 } else { 0 }
}

/// A model-frame [`NetPrior`] as a project-frame [`PriorField`]: rows flipped
/// (model y down → project y up), `sin 2θ` negated, slots mapped to copper
/// layers and the grid averaged down to at most [`MAX_NET_FIELD_CELLS`].
pub fn to_field(
    np: &NetPrior,
    slot_layer: &[Option<sparksmith_core::model::CopperLayer>; 4],
) -> Option<PriorField> {
    let (h, w) = (np.h, np.w);
    let n = h.checked_mul(w)?;
    if n == 0 || np.occ.len() != 4 * n || np.dir.len() != 8 * n || np.via.len() != n {
        return None;
    }
    let mut k = 1usize;
    while (h.div_ceil(k)) * (w.div_ceil(k)) > MAX_NET_FIELD_CELLS {
        k += 1;
    }
    let (rows, cols) = (h.div_ceil(k), w.div_ceil(k));
    let m = rows * cols;
    // Accumulate per output cell (project row order).
    let cell = |r: usize, c: usize| -> usize { (rows - 1 - r / k) * cols + c / k };
    let mut count = vec![0f32; m];
    let mut via = vec![0f32; m];
    for r in 0..h {
        for c in 0..w {
            let o = cell(r, c);
            count[o] += 1.0;
            via[o] = via[o].max(np.via[r * w + c]);
        }
    }
    let mut layers = Vec::new();
    for (slot, layer) in slot_layer.iter().enumerate() {
        let Some(layer) = layer else { continue };
        if !np.layers_present.get(slot).copied().unwrap_or(false) {
            continue;
        }
        let (mut occ, mut dx, mut dy) = (vec![0f32; m], vec![0f32; m], vec![0f32; m]);
        for r in 0..h {
            for c in 0..w {
                let (i, o) = (r * w + c, cell(r, c));
                let p = np.occ[slot * n + i];
                occ[o] += p;
                dx[o] += p * np.dir[2 * slot * n + i];
                dy[o] -= p * np.dir[(2 * slot + 1) * n + i];
            }
        }
        let mut lo = PriorLayer {
            layer: *layer,
            occ: Vec::with_capacity(m),
            dir: Vec::with_capacity(m),
        };
        for o in 0..m {
            let cnt = count[o].max(1.0);
            lo.occ.push(q_occ(occ[o] / cnt));
            let nrm = (dx[o] * dx[o] + dy[o] * dy[o]).sqrt();
            let (ux, uy) = if nrm > 1e-6 {
                (dx[o] / nrm, dy[o] / nrm)
            } else {
                (0.0, 0.0)
            };
            lo.dir.push([q_dir(ux), q_dir(uy)]);
        }
        layers.push(lo);
    }
    let pitch = np.pitch_mm * k as f64;
    // Model origin (top-left, y down) → project origin (bottom-left, y up).
    let origin = [np.origin_mm.0, -(np.origin_mm.1 + rows as f64 * pitch)];
    Some(PriorField {
        origin,
        pitch_mm: pitch,
        rows,
        cols,
        layers,
        via: via.into_iter().map(q_occ).collect(),
    })
}

impl PortalPriorBackend for HotSwapPriorBackend {
    fn tag(&self) -> String {
        let state = self.state.lock().ok();
        match state.as_ref().and_then(|s| s.loaded.as_ref()) {
            Some(l) => l.tag.clone(),
            None => format!("routing prior {} (not loaded)", self.dir.display()),
        }
    }

    fn default_tuning(&self) -> Option<PriorTuningConfig> {
        Some(self.folder_tuning())
    }

    fn predict_priors(
        &self,
        project: &Project,
        _space: &RouteSpace,
        target_nets: &[Id],
        tuning: &PriorTuningConfig,
        cancel: Option<&AtomicBool>,
    ) -> Result<PriorBatch, String> {
        self.run(project, target_nets, tuning, cancel)
    }
}

/// Every model folder's backend, keyed by folder: one per process so a
/// loaded model and its device survive between autoroutes.
#[derive(Default)]
pub struct PriorRegistry {
    backends: Mutex<BTreeMap<PathBuf, Arc<HotSwapPriorBackend>>>,
}

impl PriorRegistry {
    /// The backend for `dir` on `source`, created on first use.
    pub fn get(&self, dir: &Path, source: &DeviceSource) -> Option<Arc<HotSwapPriorBackend>> {
        let mut map = self.backends.lock().ok()?;
        Some(Arc::clone(map.entry(dir.to_path_buf()).or_insert_with(
            || Arc::new(HotSwapPriorBackend::new(dir, source.clone())),
        )))
    }
}
