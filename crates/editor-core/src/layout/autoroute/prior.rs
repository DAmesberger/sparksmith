//! Learned routing prior (`route.portal_prior`): the backend seam, its tuning
//! and the deterministic projection of a predicted copper field onto
//! [`RouteSpace`] portals and via sites.
//!
//! A [`PortalPriorBackend`] (the GPU crate `sparksmith-route-infer`; nothing in
//! this crate runs a model) predicts, per net, where its copper is likely to
//! run ([`PriorField`]: occupancy per copper layer, doubled-angle direction and
//! via likelihood on a regular grid in the project frame). [`project_prior`]
//! turns that field into soft per-portal cost multipliers and per-via-site
//! via-cost multipliers for one [`RouteSpace`]; PathFinder v2 multiplies them
//! into the net's [`PortalPricing`].
//!
//! The prior only reprices: it never forbids a portal, never relaxes a rule
//! and never touches the A* heuristic below [`PriorTuningConfig::h_scale_floor`].
//! With no backend, `prior_model = "none"` or `strength = 0`, routing is
//! bit-identical to classical routing. The projection is pure algebra (no
//! trigonometry): crossing directions are compared as doubled-angle vectors
//! `(cos 2θ, sin 2θ)` computed from coordinate differences.
use super::topo::PortalPricing;
use crate::geometry::Point;
use crate::ids::Id;
use crate::layout::route_space::RouteSpace;
use crate::model::{CopperLayer, Project};
use crate::rules::signal::RoutingStage;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;

/// Occupancy and via likelihoods are stored as `round(p · OCC_SCALE)`.
pub const OCC_SCALE: f64 = 1000.0;
/// Doubled-angle components are stored as `round(v · DIR_SCALE)`.
pub const DIR_SCALE: f64 = 10_000.0;
/// Hard bounds on every multiplier the prior emits.
pub const MIN_PRIOR_MULT: f64 = 0.55;
pub const MAX_PRIOR_MULT: f64 = 2.0;
/// Most copper layers a prior can describe (the model's four layer slots).
pub const MAX_PRIOR_LAYERS: usize = 4;
/// Largest field accepted per net (cells), bounding memory per prior.
pub const MAX_FIELD_CELLS: usize = 1 << 20;
/// Maximum stage-aligned prediction waves supported (`1..=3`).
pub const MAX_PRIOR_WAVES: u8 = 3;

/// Whether `stage` is eligible for learned prior prediction.
/// Stages 1 (`Power`), 2 (`Escapes`), and 5 (Cleanup) always skip the prior.
pub const fn stage_eligible_for_prior(stage: RoutingStage) -> bool {
    matches!(stage, RoutingStage::Critical | RoutingStage::Slow)
}

/// Storage precision the GPU backend should run in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PriorPrecision {
    /// Half precision when the device supports it (f32 otherwise).
    #[default]
    F16,
    F32,
}

/// How strongly, and where, the learned prior reprices routing. Every value
/// is read at run time (from the model folder, a tuning file, the brief or
/// command-line flags); [`PriorTuningConfig::sanitized`] clamps each to its
/// safe range.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PriorTuningConfig {
    /// Blend between classical (`0`) and full prior (`1`) pricing, `0..=1.5`.
    pub strength: f64,
    /// Portal multiplier where the prior is certain the net runs (`0.55..=1`).
    pub on_path_mult: f64,
    /// Portal multiplier where the prior is certain it does not (`1..=2`).
    pub off_path_mult: f64,
    /// Weight of the direction agreement term (`0..=0.5`).
    pub dir_weight: f64,
    /// Occupancy (`0..=1`) above which the predicted direction is trusted.
    pub occ_dir_threshold: f64,
    /// Via-cost multiplier at a likely via site (`0.55..=1`).
    pub via_on_mult: f64,
    /// Via-cost multiplier where no via is expected (`1..=2`).
    pub via_off_mult: f64,
    /// Lowest combined portal multiplier the prior may produce, which bounds
    /// the A* heuristic scale (`0.1..=1`).
    pub h_scale_floor: f64,
    /// Stage-aligned learned prior waves (`1..=3`, skipping Stages 1, 2, 5):
    /// - `1`: single wave before Stage 3+4.
    /// - `2` (default): Wave 1 for Stage 3 Critical (conditioned on Stage 1+2)
    ///   + Wave 2 for Stage 4 Slow (conditioned on Stages 1+2+3).
    /// - `3`: adds a straggler refresh wave before Stage 4 rip-up.
    pub waves: u8,
    /// Tile overlap fraction (`0..0.9`).
    pub overlap: f64,
    /// Margin around a net's pads that the prior covers, mm (`0..=50`).
    pub margin_mm: f64,
    /// GPU storage precision.
    pub precision: PriorPrecision,
    /// Nets whose pad bounding box spans less than this (width + height, mm)
    /// get no prior (`0` = every net).
    pub min_manhattan_mm: f64,
}

impl Default for PriorTuningConfig {
    fn default() -> Self {
        Self {
            strength: 1.0,
            on_path_mult: 0.70,
            off_path_mult: 1.25,
            dir_weight: 0.28,
            occ_dir_threshold: 0.25,
            via_on_mult: 0.85,
            via_off_mult: 1.15,
            h_scale_floor: 0.55,
            waves: 2,
            overlap: 0.25,
            margin_mm: 5.0,
            precision: PriorPrecision::F16,
            min_manhattan_mm: 0.0,
        }
    }
}

fn clamp_or(v: f64, lo: f64, hi: f64, default: f64) -> f64 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        default
    }
}

impl PriorTuningConfig {
    /// Every value clamped into its documented range (non-finite values fall
    /// back to the defaults).
    pub fn sanitized(&self) -> Self {
        let d = Self::default();
        Self {
            strength: clamp_or(self.strength, 0.0, 1.5, d.strength),
            on_path_mult: clamp_or(self.on_path_mult, MIN_PRIOR_MULT, 1.0, d.on_path_mult),
            off_path_mult: clamp_or(self.off_path_mult, 1.0, MAX_PRIOR_MULT, d.off_path_mult),
            dir_weight: clamp_or(self.dir_weight, 0.0, 0.5, d.dir_weight),
            occ_dir_threshold: clamp_or(self.occ_dir_threshold, 0.0, 1.0, d.occ_dir_threshold),
            via_on_mult: clamp_or(self.via_on_mult, MIN_PRIOR_MULT, 1.0, d.via_on_mult),
            via_off_mult: clamp_or(self.via_off_mult, 1.0, MAX_PRIOR_MULT, d.via_off_mult),
            h_scale_floor: clamp_or(self.h_scale_floor, 0.1, 1.0, d.h_scale_floor),
            waves: self.waves.clamp(1, MAX_PRIOR_WAVES),
            overlap: clamp_or(self.overlap, 0.0, 0.9, d.overlap),
            margin_mm: clamp_or(self.margin_mm, 0.0, 50.0, d.margin_mm),
            precision: self.precision,
            min_manhattan_mm: clamp_or(self.min_manhattan_mm, 0.0, 1000.0, d.min_manhattan_mm),
        }
    }

    /// No repricing at all: routing stays classical.
    pub fn is_inert(&self) -> bool {
        !(self.strength.is_finite() && self.strength > 0.0)
    }

    /// Lowest multiplier this tuning lets the prior emit.
    pub fn mult_floor(&self) -> f64 {
        self.h_scale_floor.clamp(MIN_PRIOR_MULT, 1.0)
    }
}

/// One copper layer of a [`PriorField`].
#[derive(Clone, Debug, PartialEq)]
pub struct PriorLayer {
    pub layer: CopperLayer,
    /// `[rows · cols]` P(net copper) · [`OCC_SCALE`].
    pub occ: Vec<u16>,
    /// `[rows · cols]` unit `(cos 2θ, sin 2θ)` · [`DIR_SCALE`], θ in the
    /// project frame (x right, y up).
    pub dir: Vec<[i16; 2]>,
}

/// A net's predicted copper on a regular grid in the project frame: cell
/// `(r, c)` is centred at `origin + ((c + ½)·pitch, (r + ½)·pitch)`.
#[derive(Clone, Debug, PartialEq)]
pub struct PriorField {
    pub origin: Point,
    pub pitch_mm: f64,
    pub rows: usize,
    pub cols: usize,
    pub layers: Vec<PriorLayer>,
    /// `[rows · cols]` P(via) · [`OCC_SCALE`].
    pub via: Vec<u16>,
}

impl PriorField {
    /// Sizes agree, the pitch is positive and the field is bounded.
    pub fn is_valid(&self) -> bool {
        let n = self.rows.saturating_mul(self.cols);
        n > 0
            && n <= MAX_FIELD_CELLS
            && self.pitch_mm.is_finite()
            && self.pitch_mm > 0.0
            && self.origin.iter().all(|v| v.is_finite())
            && self.via.len() == n
            && self.layers.len() <= MAX_PRIOR_LAYERS
            && self
                .layers
                .iter()
                .all(|l| l.occ.len() == n && l.dir.len() == n)
    }

    /// Cell index of `p`, or `None` outside the field.
    pub fn cell(&self, p: Point) -> Option<usize> {
        let cx = ((p[0] - self.origin[0]) / self.pitch_mm).floor();
        let cy = ((p[1] - self.origin[1]) / self.pitch_mm).floor();
        if !(cx.is_finite() && cy.is_finite()) || cx < 0.0 || cy < 0.0 {
            return None;
        }
        let (c, r) = (cx as usize, cy as usize);
        (c < self.cols && r < self.rows).then_some(r * self.cols + c)
    }

    fn layer(&self, layer: CopperLayer) -> Option<&PriorLayer> {
        self.layers.iter().find(|l| l.layer == layer)
    }

    /// Largest via likelihood (`0..=1`) in the 3×3 cells around `p`.
    pub fn via_near(&self, p: Point) -> f64 {
        let mut best = 0u16;
        for dy in [-1.0, 0.0, 1.0] {
            for dx in [-1.0, 0.0, 1.0] {
                let q = [p[0] + dx * self.pitch_mm, p[1] + dy * self.pitch_mm];
                if let Some(v) = self.cell(q).and_then(|i| self.via.get(i)) {
                    best = best.max(*v);
                }
            }
        }
        (f64::from(best) / OCC_SCALE).clamp(0.0, 1.0)
    }
}

/// The prior for one net.
#[derive(Clone, Debug, PartialEq)]
pub struct NetPortalPrior {
    pub net: Id,
    pub field: PriorField,
}

/// What a backend returns for one prediction.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PriorBatch {
    /// One entry per net the backend could predict (possibly none).
    pub priors: Vec<NetPortalPrior>,
    /// Backend, device, precision and model, for reports.
    pub backend: String,
    /// Wall time of the prediction, ms (measured by the backend: this crate
    /// has no clock on every target).
    pub infer_ms: f64,
}

/// A learned routing prior. Implementations must be deterministic for a given
/// model, project and tuning; an `Err` or an empty batch means "route
/// classically", never a failed autoroute.
pub trait PortalPriorBackend: Send + Sync {
    /// Short identification of the backend and loaded model.
    fn tag(&self) -> String;
    /// The tuning the loaded model ships with, used when the brief names
    /// none (read at run time, so it follows a swapped model).
    fn default_tuning(&self) -> Option<PriorTuningConfig> {
        None
    }
    /// Predict priors for `target_nets` on `project`. `space` is the route
    /// space the priors are first projected onto (a backend may use it to
    /// bound its work); projection itself happens in [`project_prior`], so a
    /// prior stays valid when the route space is rebuilt.
    fn predict_priors(
        &self,
        project: &Project,
        space: &RouteSpace,
        target_nets: &[Id],
        tuning: &PriorTuningConfig,
        cancel: Option<&AtomicBool>,
    ) -> Result<PriorBatch, String>;
}

/// A prior projected onto one [`RouteSpace`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProjectedPrior {
    /// `[layer_idx][portal_id]` multipliers (`1.0` = no opinion).
    pub portal_multipliers: Vec<Vec<f64>>,
    /// `[via_site index]` via-cost multipliers.
    pub via_multipliers: Vec<f64>,
}

/// Doubled-angle unit vector `(cos 2θ, sin 2θ)` of the direction `d`, with no
/// trigonometry: `((dx² − dy²) / |d|², 2·dx·dy / |d|²)`. `None` for a null vector.
pub fn doubled_angle(d: Point) -> Option<[f64; 2]> {
    let n2 = d[0] * d[0] + d[1] * d[1];
    (n2.is_finite() && n2 > 1e-18)
        .then(|| [(d[0] * d[0] - d[1] * d[1]) / n2, 2.0 * d[0] * d[1] / n2])
}

/// Direction factor of crossing the portal `a → b` given the predicted
/// doubled-angle direction `pred` (unit) at occupancy `occ`: a route crosses a
/// portal along its normal, whose doubled angle is the negated doubled angle
/// of the portal itself. Agreement `+1` (the predicted copper runs through the
/// portal) discounts by `dir_weight · occ`, disagreement `−1` (it runs along
/// the portal) charges as much. `1.0` below `occ_dir_threshold`.
pub fn algebraic_dir_factor(
    a: Point,
    b: Point,
    pred: [f64; 2],
    occ: f64,
    tuning: &PriorTuningConfig,
) -> f64 {
    if !occ.is_finite() || occ < tuning.occ_dir_threshold || tuning.dir_weight <= 0.0 {
        return 1.0;
    }
    let Some(portal) = doubled_angle([b[0] - a[0], b[1] - a[1]]) else {
        return 1.0;
    };
    let pn2 = pred[0] * pred[0] + pred[1] * pred[1];
    if !(pn2.is_finite() && pn2 > 1e-12) {
        return 1.0;
    }
    // Normalise without a square root: agreement = (n · p) / |p|, |p| ≤ 1, so
    // use (n · p) · min(1, 1 / |p|²) bounded to [-1, 1].
    let dot = -(portal[0] * pred[0] + portal[1] * pred[1]);
    let agree = (dot / pn2.max(1.0)).clamp(-1.0, 1.0);
    1.0 - tuning.dir_weight * occ.clamp(0.0, 1.0) * agree
}

fn blend(m: f64, tuning: &PriorTuningConfig) -> f64 {
    let s = tuning.strength;
    (1.0 + s * (m - 1.0)).clamp(tuning.mult_floor(), MAX_PRIOR_MULT)
}

/// Project `prior` onto `space`. Portals on constraint walls and layers the
/// field does not describe keep `1.0`; samples at `¼, ½, ¾` along each portal
/// give its occupancy (largest) and direction (sum). Returns `None` when the
/// tuning is inert or the field is invalid, so callers leave pricing untouched.
pub fn project_prior(
    prior: &NetPortalPrior,
    space: &RouteSpace,
    tuning: &PriorTuningConfig,
) -> Option<ProjectedPrior> {
    let f = &prior.field;
    if tuning.is_inert() || !f.is_valid() {
        return None;
    }
    let portal_multipliers = space
        .layers
        .iter()
        .map(|ls| {
            let Some(pl) = f.layer(ls.layer) else {
                return vec![1.0; ls.portals.len()];
            };
            ls.portals
                .iter()
                .map(|p| {
                    if p.is_constraint {
                        return 1.0;
                    }
                    let (mut occ, mut dir, mut seen) = (0.0_f64, [0.0_f64; 2], false);
                    for t in [0.25, 0.5, 0.75] {
                        let q = [
                            p.a[0] + t * (p.b[0] - p.a[0]),
                            p.a[1] + t * (p.b[1] - p.a[1]),
                        ];
                        if let Some(i) = f.cell(q) {
                            seen = true;
                            let o = pl
                                .occ
                                .get(i)
                                .map_or(0.0, |v| f64::from(*v) / OCC_SCALE)
                                .clamp(0.0, 1.0);
                            occ = occ.max(o);
                            if let Some(d) = pl.dir.get(i) {
                                dir[0] += o * f64::from(d[0]) / DIR_SCALE;
                                dir[1] += o * f64::from(d[1]) / DIR_SCALE;
                            }
                        }
                    }
                    if !seen {
                        // Outside the net's region: the prior expects no copper.
                        return blend(tuning.off_path_mult, tuning);
                    }
                    let base =
                        tuning.off_path_mult + (tuning.on_path_mult - tuning.off_path_mult) * occ;
                    // Normalise the occupancy-weighted direction sum to at most unit length.
                    let n2 = dir[0] * dir[0] + dir[1] * dir[1];
                    let scale = if n2 > 1.0 { 1.0 / n2 } else { 1.0 };
                    let pred = [dir[0] * scale, dir[1] * scale];
                    blend(
                        base * algebraic_dir_factor(p.a, p.b, pred, occ, tuning),
                        tuning,
                    )
                })
                .collect()
        })
        .collect();
    let via_multipliers = space
        .via_sites
        .iter()
        .map(|s| {
            let v = f.via_near(s.position);
            blend(
                tuning.via_off_mult + (tuning.via_on_mult - tuning.via_off_mult) * v,
                tuning,
            )
        })
        .collect();
    Some(ProjectedPrior {
        portal_multipliers,
        via_multipliers,
    })
}

/// Combine `prior` multipliers into `existing` ones (floorplan, learned
/// congestion), never pushing a portal below `floor` unless it already was.
pub fn combine_multipliers(existing: &mut Vec<Vec<f64>>, prior: &[Vec<f64>], floor: f64) {
    if existing.is_empty() {
        *existing = prior.to_vec();
        return;
    }
    for (dst_row, src_row) in existing.iter_mut().zip(prior) {
        for (dst, &src) in dst_row.iter_mut().zip(src_row) {
            let base = if dst.is_finite() && *dst > 0.0 {
                *dst
            } else {
                1.0
            };
            *dst = (base * src).max(base.min(floor));
        }
    }
}

/// Apply a projected prior to `pricing` (portal multipliers combined, via
/// multipliers set). Leaves `pricing` untouched for `None`.
pub fn apply_prior_to_portal_pricing(
    pricing: &mut PortalPricing,
    projected: Option<&ProjectedPrior>,
    tuning: &PriorTuningConfig,
) {
    let Some(p) = projected else { return };
    combine_multipliers(
        &mut pricing.multipliers,
        &p.portal_multipliers,
        tuning.mult_floor(),
    );
    pricing.via_multipliers = p.via_multipliers.clone();
}

/// Arithmetic mean of two projections (a differential pair's two nets), per
/// portal and via site.
pub fn merge_projections(a: &ProjectedPrior, b: &ProjectedPrior) -> ProjectedPrior {
    let avg = |x: &[f64], y: &[f64]| {
        x.iter()
            .zip(y)
            .map(|(p, q)| 0.5 * (p + q))
            .collect::<Vec<f64>>()
    };
    ProjectedPrior {
        portal_multipliers: a
            .portal_multipliers
            .iter()
            .zip(&b.portal_multipliers)
            .map(|(x, y)| avg(x, y))
            .collect(),
        via_multipliers: avg(&a.via_multipliers, &b.via_multipliers),
    }
}

/// Whether the prior may run on `project` with `brief_model`: a backend is
/// present, the brief does not say `"none"`, the tuning is not inert and the
/// board has at most four copper layers.
pub fn prior_enabled(
    project: &Project,
    brief_model: Option<&str>,
    has_backend: bool,
    tuning: &PriorTuningConfig,
) -> bool {
    has_backend
        && !brief_model.is_some_and(|m| m.trim().eq_ignore_ascii_case("none"))
        && !tuning.is_inert()
        && project.stackup.copper.len() <= MAX_PRIOR_LAYERS
}

/// Nets among `candidates` whose pads span at least `min_manhattan_mm`
/// (bounding-box width + height), sorted and deduplicated.
pub fn prior_target_nets(project: &Project, candidates: &[Id], min_manhattan_mm: f64) -> Vec<Id> {
    let wanted: BTreeSet<Id> = candidates.iter().copied().collect();
    let mut boxes: BTreeMap<Id, (Point, Point)> = BTreeMap::new();
    for p in crate::layout::pads(project) {
        if !wanted.contains(&p.net) {
            continue;
        }
        let e = boxes.entry(p.net).or_insert((p.position, p.position));
        e.0 = [e.0[0].min(p.position[0]), e.0[1].min(p.position[1])];
        e.1 = [e.1[0].max(p.position[0]), e.1[1].max(p.position[1])];
    }
    boxes
        .into_iter()
        .filter(|(_, (lo, hi))| (hi[0] - lo[0]) + (hi[1] - lo[1]) >= min_manhattan_mm)
        .map(|(net, _)| net)
        .collect()
}

/// The priors of one autoroute run, accumulated over its waves.
#[derive(Clone, Debug, Default)]
pub struct PriorRunState {
    pub priors: BTreeMap<Id, NetPortalPrior>,
    /// Backend tag of the last successful prediction.
    pub backend: Option<String>,
    /// Total inference time, ms.
    pub infer_ms: Option<f64>,
    /// Waves that ran.
    pub waves: usize,
}

impl PriorRunState {
    /// Run one prediction wave for `nets` and merge its priors (a later wave
    /// replaces earlier priors of the same net). A failing or empty
    /// prediction leaves the state as it was: those nets route classically.
    pub fn predict(
        &mut self,
        backend: &dyn PortalPriorBackend,
        project: &Project,
        space: &RouteSpace,
        nets: &[Id],
        tuning: &PriorTuningConfig,
        cancel: Option<&AtomicBool>,
    ) {
        if nets.is_empty() {
            return;
        }
        let Ok(batch) = backend.predict_priors(project, space, nets, tuning, cancel) else {
            return;
        };
        let wanted: BTreeSet<Id> = nets.iter().copied().collect();
        let mut any = false;
        for p in batch.priors {
            if wanted.contains(&p.net) && p.field.is_valid() {
                self.priors.insert(p.net, p);
                any = true;
            }
        }
        if any {
            self.backend = Some(batch.backend);
            let ms = if batch.infer_ms.is_finite() {
                batch.infer_ms.max(0.0)
            } else {
                0.0
            };
            self.infer_ms = Some(self.infer_ms.unwrap_or(0.0) + ms);
            self.waves += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(occ: u16, dir: [i16; 2], via: u16) -> PriorField {
        PriorField {
            origin: [0.0, 0.0],
            pitch_mm: 0.5,
            rows: 20,
            cols: 20,
            layers: vec![PriorLayer {
                layer: CopperLayer::Top,
                occ: vec![occ; 400],
                dir: vec![dir; 400],
            }],
            via: vec![via; 400],
        }
    }

    #[test]
    fn doubled_angle_matches_known_directions() {
        assert_eq!(doubled_angle([1.0, 0.0]), Some([1.0, 0.0]));
        assert_eq!(doubled_angle([0.0, 2.0]), Some([-1.0, 0.0]));
        let d = doubled_angle([1.0, 1.0]).unwrap_or_default();
        assert!((d[0]).abs() < 1e-12 && (d[1] - 1.0).abs() < 1e-12);
        assert_eq!(doubled_angle([0.0, 0.0]), None);
    }

    #[test]
    fn dir_factor_discounts_crossings_along_the_prediction() {
        let t = PriorTuningConfig::default();
        // Vertical portal crossed by horizontal copper (pred = horizontal: (1, 0)).
        let along = algebraic_dir_factor([0.0, 0.0], [0.0, 1.0], [1.0, 0.0], 1.0, &t);
        assert!((along - (1.0 - t.dir_weight)).abs() < 1e-12, "{along}");
        // Horizontal portal with horizontal copper: copper runs along it.
        let across = algebraic_dir_factor([0.0, 0.0], [1.0, 0.0], [1.0, 0.0], 1.0, &t);
        assert!((across - (1.0 + t.dir_weight)).abs() < 1e-12, "{across}");
        // Below the occupancy threshold the direction is ignored.
        assert_eq!(
            algebraic_dir_factor([0.0, 0.0], [0.0, 1.0], [1.0, 0.0], 0.1, &t),
            1.0
        );
    }

    #[test]
    fn sanitized_clamps_and_inert_detects_zero_strength() {
        let wild = PriorTuningConfig {
            strength: 9.0,
            on_path_mult: 0.1,
            off_path_mult: 7.0,
            h_scale_floor: f64::NAN,
            waves: 9,
            ..Default::default()
        };
        let s = wild.sanitized();
        assert_eq!(s.strength, 1.5);
        assert_eq!(s.on_path_mult, MIN_PRIOR_MULT);
        assert_eq!(s.off_path_mult, MAX_PRIOR_MULT);
        assert_eq!(s.h_scale_floor, 0.55);
        assert_eq!(s.waves, 3);
        assert!(stage_eligible_for_prior(RoutingStage::Critical));
        assert!(stage_eligible_for_prior(RoutingStage::Slow));
        assert!(!stage_eligible_for_prior(RoutingStage::Power));
        assert!(!stage_eligible_for_prior(RoutingStage::Escapes));
        assert!(
            PriorTuningConfig {
                strength: 0.0,
                ..Default::default()
            }
            .is_inert()
        );
        assert!(!PriorTuningConfig::default().is_inert());
    }

    #[test]
    fn tuning_json_round_trips_with_defaults() -> Result<(), serde_json::Error> {
        let t: PriorTuningConfig =
            serde_json::from_str(r#"{"strength": 0.5, "precision": "f32", "waves": 2}"#)?;
        assert_eq!(t.strength, 0.5);
        assert_eq!(t.precision, PriorPrecision::F32);
        assert_eq!(t.waves, 2);
        assert_eq!(t.on_path_mult, 0.70);
        assert!(serde_json::from_str::<PriorTuningConfig>(r#"{"strenght": 1}"#).is_err());
        Ok(())
    }

    #[test]
    fn combined_multipliers_never_drop_below_the_floor() {
        let mut existing = vec![vec![1.0, 0.6, 1.2]];
        combine_multipliers(&mut existing, &[vec![0.55, 0.55, 2.0]], 0.55);
        assert_eq!(existing[0][0], 0.55);
        // An existing floorplan discount below the floor stays as it was.
        assert!((existing[0][1] - 0.55).abs() < 1e-12);
        assert!((existing[0][2] - 2.4).abs() < 1e-12);
    }

    #[test]
    fn field_lookup_and_via_neighbourhood() {
        let mut f = field(0, [0, 0], 0);
        assert_eq!(f.cell([0.1, 0.1]), Some(0));
        assert_eq!(f.cell([-0.1, 0.1]), None);
        assert_eq!(f.cell([10.1, 0.1]), None);
        if let Some(v) = f.via.get_mut(21) {
            *v = 800;
        }
        assert!((f.via_near([0.25, 0.25]) - 0.8).abs() < 1e-12);
        assert_eq!(f.via_near([5.0, 5.0]), 0.0);
        assert!(f.is_valid());
        f.via.pop();
        assert!(!f.is_valid());
    }

    /// A backend predicting the same mid-confidence field for every net,
    /// covering the whole board on the top layer.
    struct ConstBackend;

    impl PortalPriorBackend for ConstBackend {
        fn tag(&self) -> String {
            "const".into()
        }

        fn predict_priors(
            &self,
            project: &Project,
            _space: &RouteSpace,
            target_nets: &[Id],
            _tuning: &PriorTuningConfig,
            _cancel: Option<&AtomicBool>,
        ) -> Result<PriorBatch, String> {
            let (cols, rows) = (40usize, 40usize);
            let [bw, bh] = project.board_size_mm();
            let pitch = (bw.max(bh) + 2.0) / 40.0;
            let n = rows * cols;
            let layers: Vec<PriorLayer> = project
                .stackup
                .layers()
                .into_iter()
                .map(|layer| PriorLayer {
                    layer,
                    occ: (0..n).map(|i| if i % 3 == 0 { 900 } else { 100 }).collect(),
                    dir: vec![[DIR_SCALE as i16, 0]; n],
                })
                .collect();
            Ok(PriorBatch {
                priors: target_nets
                    .iter()
                    .map(|&net| NetPortalPrior {
                        net,
                        field: PriorField {
                            origin: [-1.0, -1.0],
                            pitch_mm: pitch,
                            rows,
                            cols,
                            layers: layers.clone(),
                            via: (0..n).map(|i| if i % 7 == 0 { 800 } else { 0 }).collect(),
                        },
                    })
                    .collect(),
                backend: "const".into(),
                infer_ms: 1.0,
            })
        }
    }

    fn fingerprint(plan: &super::super::board::AutoroutePlan) -> (String, String, usize, usize) {
        (
            format!("{:?}", plan.edits),
            format!("{:?}", plan.report.nets),
            plan.report.tracks_added,
            plan.report.vias_added,
        )
    }

    #[test]
    fn no_backend_none_model_and_zero_strength_route_bit_identically()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use super::super::board::{AutorouteHooks, plan_autoroute, plan_autoroute_with_hooks};
        use super::super::global::AutorouteBrief;
        use super::super::profile::RoutingProfile;
        let engine = crate::Engine::demo()?;
        let mut p = engine.project().clone();
        p.tracks.clear();
        p.vias.clear();
        let profile = RoutingProfile::default();
        let classical = plan_autoroute(&p, &AutorouteBrief::default(), &profile)?;
        assert_eq!(classical.report.prior_backend, None);
        let backend = ConstBackend;
        let hooks = AutorouteHooks {
            prior: Some(&backend),
            ..Default::default()
        };
        // Decision D1: default profile (`experimental_neural_prior: false`) with
        // no explicit `prior_model` keeps neural priors OFF even when a backend
        // is attached, routing bit-identically to classical.
        let default_off =
            plan_autoroute_with_hooks(&p, &AutorouteBrief::default(), &profile, &hooks)?;
        assert_eq!(fingerprint(&default_off), fingerprint(&classical));
        assert_eq!(default_off.report.prior_backend, None);

        let opt_in_profile = RoutingProfile {
            experimental_neural_prior: true,
            ..profile.clone()
        };
        let zero = AutorouteBrief {
            prior_tuning: Some(PriorTuningConfig {
                strength: 0.0,
                ..Default::default()
            }),
            ..Default::default()
        };
        let off = AutorouteBrief {
            prior_model: Some("none".into()),
            ..Default::default()
        };
        for brief in [zero, off] {
            let plan = plan_autoroute_with_hooks(&p, &brief, &opt_in_profile, &hooks)?;
            assert_eq!(
                fingerprint(&plan),
                fingerprint(&classical),
                "{:?}",
                brief.prior_model
            );
            assert_eq!(plan.report.prior_backend, None);
        }
        // Explicitly opted-in full strength runs the prior and reports it.
        let on =
            plan_autoroute_with_hooks(&p, &AutorouteBrief::default(), &opt_in_profile, &hooks)?;
        assert_eq!(on.report.prior_backend.as_deref(), Some("const"));
        assert!(on.report.prior_nets.is_some_and(|n| n > 0));
        assert_eq!(on.report.prior_infer_ms, Some(1.0));
        Ok(())
    }

    #[test]
    fn projection_is_inert_at_zero_strength_and_bounded_otherwise()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let engine = crate::Engine::demo()?;
        let p = engine.project().clone();
        let space = RouteSpace::of(&p);
        let backend = ConstBackend;
        let nets: Vec<Id> = p.nets.iter().map(|n| n.id).take(1).collect();
        let batch =
            backend.predict_priors(&p, &space, &nets, &PriorTuningConfig::default(), None)?;
        let prior = batch.priors.first().ok_or("no prior")?;
        let zero = PriorTuningConfig {
            strength: 0.0,
            ..Default::default()
        };
        assert_eq!(project_prior(prior, &space, &zero), None);
        let t = PriorTuningConfig::default();
        let proj = project_prior(prior, &space, &t).ok_or("no projection")?;
        assert_eq!(proj.portal_multipliers.len(), space.layers.len());
        assert_eq!(proj.via_multipliers.len(), space.via_sites.len());
        let all = proj
            .portal_multipliers
            .iter()
            .flatten()
            .chain(&proj.via_multipliers);
        assert!(
            all.clone()
                .all(|m| (t.mult_floor()..=MAX_PRIOR_MULT).contains(m))
        );
        assert!(all.clone().any(|m| *m < 1.0) && all.clone().any(|m| *m > 1.0));
        // Pricing with the prior keeps every multiplier at or above the floor.
        let mut pricing = PortalPricing::default();
        apply_prior_to_portal_pricing(&mut pricing, Some(&proj), &t);
        assert!(pricing.min_discount().is_none_or(|m| m >= t.mult_floor()));
        Ok(())
    }

    #[test]
    fn blend_respects_strength_and_bounds() {
        let t = PriorTuningConfig::default();
        assert_eq!(
            blend(
                0.7,
                &PriorTuningConfig {
                    strength: 0.0,
                    ..t.clone()
                }
            ),
            1.0
        );
        assert!((blend(0.7, &t) - 0.7).abs() < 1e-12);
        assert_eq!(blend(0.1, &t), t.mult_floor());
        assert_eq!(blend(5.0, &t), MAX_PRIOR_MULT);
        let _ = field(1000, [DIR_SCALE as i16, 0], 1000);
    }
}
