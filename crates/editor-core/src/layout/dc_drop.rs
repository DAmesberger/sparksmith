//! Pure-Rust deterministic DC-drop & current-density solver over copper pours,
//! routed tracks, and opt-in hypothetical planning planes.
//!
//! Discretizes the conducting copper mask onto a uniform Cartesian grid with
//! sheet resistance `R_sq = rho_Cu / t_foil`, models optional thermal spoke
//! series resistance at pad contacts and via-barrel resistance across layers,
//! and solves the resulting symmetric positive-definite sparse Laplacian with
//! Jacobi-preconditioned Conjugate Gradient (PCG) to verified residual
//! tolerances and counted iteration budgets.
//!
//! Never invents load currents on authoritative power plans or silently replaces
//! a narrow/broken trace with a full-board copper plane.
use super::copper::CopperRing;
use super::fill::geom::{Region, RegionIndex};
use crate::geometry::{Bounds, Point, distance};
use crate::ids::Id;
use crate::model::board::flatten;
use crate::model::floorplan::{PowerCarrier, PowerRailPlan};
use crate::model::{CopperLayer, Project};
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};

pub mod kkt_tree;
pub mod multigrid;

pub use kkt_tree::{
    BranchCurrentBasis, KktBranchSizing, KktTreeConfig, KktTreePlan, LoadSink, PdnDiagnostic,
    PdnDiagnosticKind, ReturnViaPlan, SupplySource, ViaClusterPlan, derive_rail_power_tree,
    plan_return_vias, plan_via_cluster, size_rail_kkt_tree,
};
pub use multigrid::{MultigridHierarchy, MultigridMode, MultigridPdnBackend};

/// Standard annealed copper resistivity at 20 °C (IEC 60028 / IACS), Ω·mm
/// (`1.7241e-8 Ω·m`).
pub const COPPER_RESISTIVITY_OHM_MM: f64 = 1.7241e-5;

/// Default copper foil thickness (1 oz = 35 µm) when stackup span is unavailable.
pub const DEFAULT_FOIL_THICKNESS_MM: f64 = 0.035;

/// Nominal reference branch current (A) used ONLY when a board has no explicit
/// power plan currents for interactive 3D impedance visualization; always
/// flagged via [`RailPdnAssumptions::is_reference_current`].
pub const NOMINAL_REF_CURRENT_A: f64 = 1.0;

/// Flattening tolerance (mm) for board outlines in opt-in hypothetical plane mode.
const OUTLINE_FLATTEN_MM: f64 = 0.25;

/// Default maximum grid cells along the longer bounding-box axis.
const DEFAULT_MAX_GRID_AXIS: usize = 96;

/// Maximum grid cells along the longer bounding-box axis for full-field PDN
/// solves (including `wgpu` GPU compute backends up to `512×512`).
pub const MAX_PDN_GRID_AXIS: usize = 512;

/// Minimum grid cells along the shorter bounding-box axis when copper spans it.
const MIN_GRID_AXIS: usize = 8;

/// Maximum PCG iterations (deterministic counted budget).
const MAX_PCG_ITERS: usize = 2_000;

/// Relative L2 residual convergence tolerance for Jacobi-PCG.
const PCG_REL_TOL: f64 = 1e-8;

/// Verified relative infinity-norm residual tolerance `||A v - b||_inf / max(||b||_inf, eps)`
/// required before any CPU or GPU backend may report `converged == true`.
pub const PDN_RESIDUAL_TOL: f64 = 1e-5;

/// How copper geometry is sourced for a board-level rail PDN model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum CopperModel {
    /// Model ONLY actual copper present on the target layer for the rail:
    /// computed pours/fills plus polygonized routed tracks, pads, and vias on
    /// that layer. Never substitutes the full board outline when copper is
    /// missing or broken.
    #[default]
    ActualCopper,
    /// Opt-in planning mode: model a hypothetical full-board copper plane
    /// (board outline minus cutouts) to evaluate what a dedicated plane would
    /// achieve before pouring copper.
    HypotheticalPlane,
}

impl CopperModel {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ActualCopper => "Actual copper",
            Self::HypotheticalPlane => "Hypothetical plane",
        }
    }
}

/// Explicit record of every copper and contact assumption used to build a
/// [`RailPdnModel`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RailPdnAssumptions {
    pub copper_model: CopperModel,
    /// Computed fills on `layer` contributed copper polygons.
    pub has_pours: bool,
    /// Routed tracks on `layer` were polygonized into the conducting mask.
    pub has_tracks: bool,
    /// Nominal reference current was used because no authoritative floorplan
    /// current was declared.
    pub is_reference_current: bool,
    /// Source or sink contacts were inferred from pad heuristics rather than
    /// declared floorplan power-tree entries.
    pub inferred_contacts: bool,
    /// Synthetic bounding-box contacts (15% / 85%) were placed (allowed only in
    /// [`CopperModel::HypotheticalPlane`]).
    pub synthetic_contacts: bool,
}

/// Complete core-built PDN solve specification for one rail on a [`Project`].
#[derive(Clone, Debug)]
pub struct RailPdnModel {
    pub rail_net: Id,
    pub rail_name: String,
    pub layer: CopperLayer,
    pub request: DcDropRequest,
    pub assumptions: RailPdnAssumptions,
}

/// Structured refusal reasons when a rail cannot be modeled under the chosen
/// [`CopperModel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RailPdnError {
    NetNotFound,
    NoCopperOnLayer {
        rail_name: String,
        layer: CopperLayer,
    },
    NoBoardOutline {
        rail_name: String,
    },
    MissingContacts {
        rail_name: String,
        layer: CopperLayer,
    },
}

impl std::fmt::Display for RailPdnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NetNotFound => write!(f, "Selected rail net no longer exists"),
            Self::NoCopperOnLayer { rail_name, layer } => write!(
                f,
                "No routed tracks or computed pours for {rail_name} on {} (enable Hypothetical plane mode to preview an unpoured plane)",
                layer.name()
            ),
            Self::NoBoardOutline { rail_name } => {
                write!(f, "No valid board outline found for {rail_name}")
            }
            Self::MissingContacts { rail_name, layer } => write!(
                f,
                "Missing source or load contacts for {rail_name} on {}",
                layer.name()
            ),
        }
    }
}

/// Why an individual load contact could not contribute current to the solve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum UnresolvedLoadReason {
    /// Contact lies outside copper beyond `radius_mm + grid_pitch`.
    OffCopper,
    /// Contact touches copper, but on an island electrically disconnected from all sources.
    DisconnectedFromSource,
    /// Load current was explicitly unknown (`None`).
    UnknownCurrent,
    /// Load cells are completely shorted into a Dirichlet source contact.
    OverlapsSource,
}

/// Explicit report of a load contact that did not inject current into the solve.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UnresolvedLoad {
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub position: PointNm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_a: Option<f64>,
    pub reason: UnresolvedLoadReason,
}

/// Copper contact boundary for DC-drop analysis.
#[derive(Clone, Debug, PartialEq)]
pub struct DcContact {
    /// Optional human/load identity (e.g. `"U2"` or `"J1.1"`).
    pub label: Option<String>,
    /// Contact centre on the board, mm.
    pub position: Point,
    /// Contact radius on the copper plane (pad/via land radius), mm.
    pub radius_mm: f64,
    /// Optional per-contact load current in Amperes (for sinks).
    /// When any sink specifies `current_a` or `unknown_current`, each sink
    /// draws only its own `current_a` across its own reachable free cells.
    pub current_a: Option<f64>,
    /// Marks a sink whose individual current is explicitly unknown (`None`).
    pub unknown_current: bool,
    /// Optional thermal-relief spoke geometry `(spoke_count, spoke_width_mm, spoke_length_mm)`.
    /// When present, adds series contact resistance `R_spoke = R_sq * len / (count * width)`.
    pub thermal_spokes: Option<(usize, f64, f64)>,
}

impl DcContact {
    /// Construct a plain contact without per-load current or thermal spokes.
    pub fn new(position: Point, radius_mm: f64) -> Self {
        Self {
            label: None,
            position,
            radius_mm,
            current_a: None,
            unknown_current: false,
            thermal_spokes: None,
        }
    }

    /// Construct a labeled load contact with explicit optional current (`None`
    /// marks `unknown_current = true`).
    pub fn load(
        label: impl Into<String>,
        position: Point,
        radius_mm: f64,
        current_a: Option<f64>,
    ) -> Self {
        let valid_current = current_a.filter(|&v| v.is_finite() && v > 0.0);
        Self {
            label: Some(label.into()),
            position,
            radius_mm,
            current_a: valid_current,
            unknown_current: current_a.is_none(),
            thermal_spokes: None,
        }
    }
}

/// Optional via barrel stitching resistance in series with the plane branch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViaBarrelSpec {
    /// Number of parallel vias carrying this branch current.
    pub count: usize,
    /// Finished hole diameter, mm.
    pub drill_mm: f64,
    /// Plated copper barrel wall thickness, mm (e.g. `0.020` for 20 µm plating).
    pub plating_mm: f64,
    /// Span length between connected copper layers, mm.
    pub span_mm: f64,
}

impl ViaBarrelSpec {
    /// Equivalent DC resistance (Ω) of `count` identical parallel plated via
    /// barrels, using exact cylindrical shell cross-section
    /// `A = pi * (d_drill - t_plate) * t_plate` (bounded below by a thin cylinder).
    pub fn resistance_ohm(&self, resistivity_ohm_mm: f64) -> f64 {
        if self.count == 0
            || !self.drill_mm.is_finite()
            || !self.plating_mm.is_finite()
            || !self.span_mm.is_finite()
            || self.drill_mm <= 0.0
            || self.plating_mm <= 0.0
            || self.span_mm <= 0.0
        {
            return 0.0;
        }
        let eff_t = self.plating_mm.min(self.drill_mm * 0.5);
        let mean_d = (self.drill_mm - eff_t).max(eff_t);
        let area_mm2 = std::f64::consts::PI * mean_d * eff_t;
        let single_r = resistivity_ohm_mm * self.span_mm / area_mm2;
        single_r / (self.count as f64)
    }
}

/// Input specification for one two-terminal (or multi-sink) planar DC-drop solve.
#[derive(Clone, Debug)]
pub struct DcDropRequest {
    /// Conducting copper regions (outer CCW ring + CW hole rings) on the layer.
    pub regions: Vec<Region>,
    /// Copper foil thickness on the layer, mm.
    pub foil_thickness_mm: f64,
    /// Copper bulk resistivity, Ω·mm (default [`COPPER_RESISTIVITY_OHM_MM`]).
    pub resistivity_ohm_mm: f64,
    /// Source (voltage-entry) contacts held at reference potential.
    pub sources: Vec<DcContact>,
    /// Sink (load) contacts. When any sink specifies `current_a` or
    /// `unknown_current`, each sink draws its own current on its own reachable
    /// cells; otherwise `current_a` is divided uniformly across sinks (with
    /// disconnected/off-copper sinks reported unresolved rather than shifting
    /// their share onto surviving sinks).
    pub sinks: Vec<DcContact>,
    /// Total branch current in Amperes when sinks do not carry per-load currents.
    pub current_a: f64,
    /// Optional series via barrel stack transitioning into/out of the plane.
    pub via_barrels: Option<ViaBarrelSpec>,
    /// Maximum grid cells along the longer bounding axis (default 96).
    pub max_grid_axis: usize,
}

impl DcDropRequest {
    pub fn sheet_resistance_ohm_per_sq(&self) -> f64 {
        self.resistivity_ohm_mm / self.foil_thickness_mm
    }
}

/// Deterministic DC-drop solution over a copper pour, trace, or plane.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DcDropResult {
    /// Equivalent source-to-sink resistance including plane, thermal spokes,
    /// and optional via barrels, Ω.
    pub r_eq_ohm: f64,
    /// Plane-only copper resistance (excluding spokes & vias), Ω.
    pub r_plane_ohm: f64,
    /// Series thermal spoke contact resistance, Ω.
    pub r_spokes_ohm: f64,
    /// Series via barrel resistance, Ω.
    pub r_vias_ohm: f64,
    /// Total effective voltage drop `I_applied * R_eq`, Volts.
    pub delta_v_v: f64,
    /// Peak current density hotspot location on the board (integer nanometres).
    pub hotspot: PointNm,
    /// Peak surface current density magnitude at `hotspot`, A/mm².
    pub j_max_a_per_mm2: f64,
    /// Grid dimensions `(nx, ny)` and active copper cell count.
    pub grid_nx: usize,
    pub grid_ny: usize,
    pub active_cells: usize,
    /// Solver iterations executed and whether the verified discrete residual converged.
    pub iterations: usize,
    pub converged: bool,
    /// Verified discrete relative infinity-norm residual `||A v - b||_inf / max(||b||_inf, eps)`.
    #[serde(default)]
    pub relative_residual: f64,
    /// Total load current actually injected into reachable free sink cells (Amperes).
    #[serde(default)]
    pub applied_current_a: f64,
    /// Loads that could not be mapped, lay on a disconnected island, or had unknown current.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_loads: Vec<UnresolvedLoad>,
}

/// Full-grid 2D voltage-drop and current-density field over a copper pour, trace,
/// or plane, suitable for both CPU inspection and GPU heatmap overlays (`nx * ny`
/// row-major).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DcDropField {
    /// Grid bounding box in integer nanometres `[min, max]`.
    pub bounds_nm: [PointNm; 2],
    pub nx: usize,
    pub ny: usize,
    /// Per-cell solved voltage relative to source reference (Volts), length `nx * ny`.
    pub voltage_v: Vec<f32>,
    /// Per-cell surface current density magnitude (A/mm²), length `nx * ny`.
    pub current_density_a_per_mm2: Vec<f32>,
    /// Per-cell active copper mask (`1` = reachable conducting copper, `0` = void), length `nx * ny`.
    pub mask: Vec<u8>,
    /// Minimum voltage across active copper cells, Volts.
    pub v_min: f32,
    /// Maximum voltage across active copper cells, Volts.
    pub v_max: f32,
    /// Peak current density across active copper cells, A/mm².
    pub j_max: f32,
}

/// Exported Cartesian finite-volume PDN conductance system ready for either
/// [`CpuPdnGridBackend`] or an external GPU compute solver (`wgpu`, up to `512×512`).
#[derive(Clone, Debug, PartialEq)]
pub struct DcGridSystem {
    /// Grid bounding box in millimetres `[min, max]`.
    pub bounds_mm: [Point; 2],
    /// Grid bounding box in integer nanometres `[min, max]`.
    pub bounds_nm: [PointNm; 2],
    pub nx: usize,
    pub ny: usize,
    /// Grid cell spacing in millimetres.
    pub dx_mm: f64,
    pub dy_mm: f64,
    /// Uniform horizontal and vertical adjacent-cell conductances, Siemens.
    pub gx_s: f64,
    pub gy_s: f64,
    /// Copper foil thickness (mm) and sheet resistance (Ω/sq).
    pub foil_thickness_mm: f64,
    pub sheet_resistance_ohm_per_sq: f64,
    /// Per-cell reachable conducting copper mask (`1` active, `0` inactive), length `nx * ny`.
    pub mask: Vec<u8>,
    /// Per-cell Dirichlet anchor flag (`1` fixed at `dirichlet_v[idx]`, `0` free), length `nx * ny`.
    pub is_dirichlet: Vec<u8>,
    /// Per-cell Dirichlet boundary potential (Volts, `0.0` at sources), length `nx * ny`.
    pub dirichlet_v: Vec<f64>,
    /// Per-cell diagonal conductance `sum(G_neighbors)` (Siemens), length `nx * ny`.
    pub diag_g: Vec<f64>,
    /// Per-cell injected current right-hand side (Amperes), length `nx * ny`.
    pub rhs_a: Vec<f64>,
    /// Linear cell indices (`iy * nx + ix`) covered by source contacts.
    pub source_cells: Vec<usize>,
    /// Linear cell indices (`iy * nx + ix`) covered by reachable sink contacts.
    pub sink_cells: Vec<usize>,
    /// Total copper cells inside the layer mask (for [`DcDropResult::active_cells`]).
    pub total_copper_cells: usize,
    /// Total current actually injected across reachable free sink cells (Amperes).
    pub applied_current_a: f64,
    /// Indices into `req.sources` that successfully mapped to copper.
    pub resolved_source_indices: Vec<usize>,
    /// Indices into `req.sinks` that successfully injected current on reachable copper.
    pub resolved_sink_indices: Vec<usize>,
    /// Individual load contacts that could not be resolved or had unknown current.
    pub unresolved_loads: Vec<UnresolvedLoad>,
}

/// Solved nodal voltage field returned by a [`PdnGridBackend`].
#[derive(Clone, Debug, PartialEq)]
pub struct PdnGridSolution {
    /// Per-cell voltage (Volts), length `nx * ny` (`0.0` on masked-out cells).
    pub voltage_v: Vec<f64>,
    pub iterations: usize,
    pub converged: bool,
}

/// Compute the discrete relative infinity-norm residual
/// `||A v - b||_inf / max(||b||_inf, eps)` of candidate nodal voltages
/// `voltages` against `system`.
///
/// Returns `f64::INFINITY` if `voltages.len() != system.nx * system.ny` or any
/// active cell voltage is non-finite.
pub fn relative_residual(system: &DcGridSystem, voltages: &[f64]) -> f64 {
    const EPS: f64 = 1e-18;
    let nx = system.nx;
    let ny = system.ny;
    let total = nx.saturating_mul(ny);
    if total == 0 || voltages.len() != total {
        return f64::INFINITY;
    }

    let mut max_r = 0.0_f64;
    let mut max_b = 0.0_f64;

    for iy in 0..ny {
        for ix in 0..nx {
            let cell = iy * nx + ix;
            if system.mask[cell] == 0 {
                continue;
            }
            let vu = voltages[cell];
            if !vu.is_finite() {
                return f64::INFINITY;
            }
            if system.is_dirichlet[cell] != 0 {
                let err_i = system.diag_g[cell] * (vu - system.dirichlet_v[cell]).abs();
                max_r = max_r.max(err_i);
                continue;
            }

            let mut ax = system.diag_g[cell] * vu;
            let mut b_eff = system.rhs_a[cell];

            if ix > 0 && system.mask[cell - 1] != 0 {
                ax -= system.gx_s * voltages[cell - 1];
                if system.is_dirichlet[cell - 1] != 0 {
                    b_eff += system.gx_s * system.dirichlet_v[cell - 1];
                }
            }
            if ix + 1 < nx && system.mask[cell + 1] != 0 {
                ax -= system.gx_s * voltages[cell + 1];
                if system.is_dirichlet[cell + 1] != 0 {
                    b_eff += system.gx_s * system.dirichlet_v[cell + 1];
                }
            }
            if iy > 0 && system.mask[cell - nx] != 0 {
                ax -= system.gy_s * voltages[cell - nx];
                if system.is_dirichlet[cell - nx] != 0 {
                    b_eff += system.gy_s * system.dirichlet_v[cell - nx];
                }
            }
            if iy + 1 < ny && system.mask[cell + nx] != 0 {
                ax -= system.gy_s * voltages[cell + nx];
                if system.is_dirichlet[cell + nx] != 0 {
                    b_eff += system.gy_s * system.dirichlet_v[cell + nx];
                }
            }

            let r = (ax - system.rhs_a[cell]).abs();
            if !r.is_finite() {
                return f64::INFINITY;
            }
            max_r = max_r.max(r);
            max_b = max_b.max(b_eff.abs());
        }
    }

    if max_b <= EPS {
        if max_r <= EPS { 0.0 } else { max_r / EPS }
    } else {
        max_r / max_b
    }
}

/// Pluggable solver backend for [`DcGridSystem`] (pure-Rust CPU Jacobi-PCG
/// default, or desktop `wgpu` GPU compute solver up to `512×512`).
pub trait PdnGridBackend: Send + Sync {
    fn solve_grid(&self, system: &DcGridSystem) -> PdnGridSolution;
}

/// Deterministic pure-Rust CPU $O(N)$ Geometric Multigrid backend (default).
///
/// Uses [`MultigridPdnBackend`] (symmetric V-cycle preconditioned CG with
/// Red-Black Gauss-Seidel smoothing, operator-masked bilinear prolongation,
/// exact transpose full-weighting restriction, and exact coarsest Cholesky),
/// falling back to [`JacobiPcgPdnBackend`] only if an exotic disconnected
/// corner case ever exceeds the multigrid budget.
#[derive(Clone, Copy, Debug, Default)]
pub struct CpuPdnGridBackend;

impl PdnGridBackend for CpuPdnGridBackend {
    fn solve_grid(&self, system: &DcGridSystem) -> PdnGridSolution {
        let mg_sol = MultigridPdnBackend::default().solve_grid(system);
        if mg_sol.converged {
            return mg_sol;
        }
        JacobiPcgPdnBackend.solve_grid(system)
    }
}

/// Reference deterministic pure-Rust CPU Jacobi-preconditioned Conjugate
/// Gradient backend, retained for numerical equivalence testing and fallback.
#[derive(Clone, Copy, Debug, Default)]
pub struct JacobiPcgPdnBackend;

impl PdnGridBackend for JacobiPcgPdnBackend {
    fn solve_grid(&self, system: &DcGridSystem) -> PdnGridSolution {
        let total = system.nx * system.ny;
        let mut full_v = vec![0.0_f64; total];

        // Assign compact indices to active non-Dirichlet cells.
        let mut cell_to_free: Vec<Option<usize>> = vec![None; total];
        let mut free_to_cell: Vec<usize> = Vec::new();
        for idx in 0..total {
            if system.mask[idx] != 0 {
                if system.is_dirichlet[idx] != 0 {
                    full_v[idx] = system.dirichlet_v[idx];
                } else {
                    cell_to_free[idx] = Some(free_to_cell.len());
                    free_to_cell.push(idx);
                }
            }
        }
        let m = free_to_cell.len();
        if m == 0 {
            return PdnGridSolution {
                voltage_v: full_v,
                iterations: 0,
                converged: true,
            };
        }

        let nx = system.nx;
        let ny = system.ny;
        let mut diag = vec![0.0_f64; m];
        let mut rows: Vec<Vec<(usize, f64)>> = vec![Vec::with_capacity(4); m];
        let mut rhs = vec![0.0_f64; m];

        for (fi, &cell) in free_to_cell.iter().enumerate() {
            let ix = cell % nx;
            let iy = cell / nx;
            diag[fi] = system.diag_g[cell].max(1e-18);
            let mut b = system.rhs_a[cell];

            // 4-neighbor finite-volume stencil.
            if ix > 0 {
                let nb = cell - 1;
                if system.mask[nb] != 0 {
                    if let Some(fj) = cell_to_free[nb] {
                        rows[fi].push((fj, system.gx_s));
                    } else if system.is_dirichlet[nb] != 0 {
                        b += system.gx_s * system.dirichlet_v[nb];
                    }
                }
            }
            if ix + 1 < nx {
                let nb = cell + 1;
                if system.mask[nb] != 0 {
                    if let Some(fj) = cell_to_free[nb] {
                        rows[fi].push((fj, system.gx_s));
                    } else if system.is_dirichlet[nb] != 0 {
                        b += system.gx_s * system.dirichlet_v[nb];
                    }
                }
            }
            if iy > 0 {
                let nb = cell - nx;
                if system.mask[nb] != 0 {
                    if let Some(fj) = cell_to_free[nb] {
                        rows[fi].push((fj, system.gy_s));
                    } else if system.is_dirichlet[nb] != 0 {
                        b += system.gy_s * system.dirichlet_v[nb];
                    }
                }
            }
            if iy + 1 < ny {
                let nb = cell + nx;
                if system.mask[nb] != 0 {
                    if let Some(fj) = cell_to_free[nb] {
                        rows[fi].push((fj, system.gy_s));
                    } else if system.is_dirichlet[nb] != 0 {
                        b += system.gy_s * system.dirichlet_v[nb];
                    }
                }
            }
            rhs[fi] = b;
        }

        let iter_budget = MAX_PCG_ITERS.max((nx + ny) * 16);
        let (x, iterations, pcg_converged) =
            jacobi_pcg(&diag, &rows, &rhs, iter_budget, PCG_REL_TOL);
        for (fi, &cell) in free_to_cell.iter().enumerate() {
            full_v[cell] = x[fi];
        }
        let residual = relative_residual(system, &full_v);
        let converged = pcg_converged && residual.is_finite() && residual <= PDN_RESIDUAL_TOL;

        PdnGridSolution {
            voltage_v: full_v,
            iterations,
            converged,
        }
    }
}

/// Build the full Cartesian [`DcGridSystem`] for `req` (supporting grid axes up
/// to [`MAX_PDN_GRID_AXIS`] = 512). Returns `None` if inputs are invalid, copper
/// is empty, all sources are off-copper, or all sinks are off-copper /
/// electrically disconnected from all sources.
pub fn build_dc_grid_system(req: &DcDropRequest) -> Option<DcGridSystem> {
    let per_load_mode = req
        .sinks
        .iter()
        .any(|s| s.current_a.is_some() || s.unknown_current);
    if !per_load_mode && (!req.current_a.is_finite() || req.current_a <= 0.0) {
        return None;
    }
    if !req.foil_thickness_mm.is_finite()
        || req.foil_thickness_mm <= 0.0
        || !req.resistivity_ohm_mm.is_finite()
        || req.resistivity_ohm_mm <= 0.0
        || req.regions.is_empty()
        || req.sources.is_empty()
        || req.sinks.is_empty()
    {
        return None;
    }

    let bounds = regions_bounds(&req.regions)?;
    let width_mm = (bounds.max[0] - bounds.min[0]).max(1e-6);
    let height_mm = (bounds.max[1] - bounds.min[1]).max(1e-6);
    let max_axis = req
        .max_grid_axis
        .clamp(MIN_GRID_AXIS, MAX_PDN_GRID_AXIS.max(MIN_GRID_AXIS));
    let major = width_mm.max(height_mm);
    let h = major / (max_axis as f64);
    let nx = ((width_mm / h).round() as usize).clamp(MIN_GRID_AXIS, max_axis);
    let ny = ((height_mm / h).round() as usize).clamp(MIN_GRID_AXIS, max_axis);
    let dx = width_mm / (nx as f64);
    let dy = height_mm / (ny as f64);

    let index = RegionIndex::new(&req.regions);
    let total = nx * ny;
    let mut cell_to_node: Vec<Option<usize>> = vec![None; total];
    let mut node_coords: Vec<(usize, usize)> = Vec::new();
    for iy in 0..ny {
        let cy = bounds.min[1] + (iy as f64 + 0.5) * dy;
        for ix in 0..nx {
            let cx = bounds.min[0] + (ix as f64 + 0.5) * dx;
            if index.region_at([cx, cy]).is_some() {
                let nid = node_coords.len();
                cell_to_node[iy * nx + ix] = Some(nid);
                node_coords.push((ix, iy));
            }
        }
    }
    let n = node_coords.len();
    if n < 2 {
        return None;
    }

    // Map each source contact with bounded snapping (`<= radius + grid_pitch`).
    let mut source_nodes = Vec::new();
    let mut resolved_source_indices = Vec::new();
    for (idx, src) in req.sources.iter().enumerate() {
        let mapped = map_contact_to_nodes_bounded(src, &bounds, nx, ny, dx, dy, &cell_to_node);
        if !mapped.is_empty() {
            resolved_source_indices.push(idx);
            source_nodes.extend(mapped);
        }
    }
    source_nodes.sort_unstable();
    source_nodes.dedup();
    if source_nodes.is_empty() {
        return None;
    }

    // BFS over 4-neighbor active copper cells starting from source nodes.
    let mut visited = vec![false; n];
    let mut queue = VecDeque::new();
    for &s in &source_nodes {
        if !visited[s] {
            visited[s] = true;
            queue.push_back(s);
        }
    }
    while let Some(u) = queue.pop_front() {
        let (ix, iy) = node_coords[u];
        let neighbors = [
            (ix > 0).then(|| iy * nx + (ix - 1)),
            (ix + 1 < nx).then(|| iy * nx + (ix + 1)),
            (iy > 0).then(|| (iy - 1) * nx + ix),
            (iy + 1 < ny).then(|| (iy + 1) * nx + ix),
        ];
        for nb_cell in neighbors.into_iter().flatten() {
            if let Some(v) = cell_to_node[nb_cell]
                && !visited[v]
            {
                visited[v] = true;
                queue.push_back(v);
            }
        }
    }

    let r_sq = req.sheet_resistance_ohm_per_sq();
    let g_sheet = 1.0 / r_sq;
    let gx_s = g_sheet * (dy / dx);
    let gy_s = g_sheet * (dx / dy);

    let mut mask = vec![0u8; total];
    for (u, &(ix, iy)) in node_coords.iter().enumerate() {
        if visited[u] {
            mask[iy * nx + ix] = 1;
        }
    }

    let mut is_dirichlet = vec![0u8; total];
    let dirichlet_v = vec![0.0_f64; total];
    let mut source_cells = Vec::with_capacity(source_nodes.len());
    for &s in &source_nodes {
        let (ix, iy) = node_coords[s];
        let cell = iy * nx + ix;
        is_dirichlet[cell] = 1;
        source_cells.push(cell);
    }

    // Map each sink contact independently, preserving per-load current and
    // reporting off-copper, disconnected-island, or unknown-current loads.
    let uniform_share = if !per_load_mode {
        req.current_a / (req.sinks.len() as f64)
    } else {
        0.0
    };
    let mut rhs_a = vec![0.0_f64; total];
    let mut sink_cells = Vec::new();
    let mut resolved_sink_indices = Vec::new();
    let mut unresolved_loads = Vec::new();
    let mut applied_current_a = 0.0_f64;
    let mut any_reachable_sink = false;

    for (idx, sink) in req.sinks.iter().enumerate() {
        let pos_nm = point_mm_to_nm(sink.position);
        let mapped = map_contact_to_nodes_bounded(sink, &bounds, nx, ny, dx, dy, &cell_to_node);
        if mapped.is_empty() {
            unresolved_loads.push(UnresolvedLoad {
                index: idx,
                label: sink.label.clone(),
                position: pos_nm,
                current_a: if per_load_mode {
                    sink.current_a
                } else {
                    Some(uniform_share)
                },
                reason: UnresolvedLoadReason::OffCopper,
            });
            continue;
        }
        let reachable_nodes: Vec<usize> = mapped.into_iter().filter(|&u| visited[u]).collect();
        if reachable_nodes.is_empty() {
            unresolved_loads.push(UnresolvedLoad {
                index: idx,
                label: sink.label.clone(),
                position: pos_nm,
                current_a: if per_load_mode {
                    sink.current_a
                } else {
                    Some(uniform_share)
                },
                reason: UnresolvedLoadReason::DisconnectedFromSource,
            });
            continue;
        }
        any_reachable_sink = true;

        let mut load_free_cells = Vec::new();
        for u in reachable_nodes {
            let (ix, iy) = node_coords[u];
            let cell = iy * nx + ix;
            sink_cells.push(cell);
            if is_dirichlet[cell] == 0 {
                load_free_cells.push(cell);
            }
        }

        let load_current = if per_load_mode {
            if sink.unknown_current {
                None
            } else {
                sink.current_a.filter(|&v| v.is_finite() && v > 0.0)
            }
        } else {
            Some(uniform_share)
        };

        let Some(i_load) = load_current else {
            unresolved_loads.push(UnresolvedLoad {
                index: idx,
                label: sink.label.clone(),
                position: pos_nm,
                current_a: None,
                reason: UnresolvedLoadReason::UnknownCurrent,
            });
            continue;
        };

        if load_free_cells.is_empty() {
            unresolved_loads.push(UnresolvedLoad {
                index: idx,
                label: sink.label.clone(),
                position: pos_nm,
                current_a: Some(i_load),
                reason: UnresolvedLoadReason::OverlapsSource,
            });
            continue;
        }

        let i_per_cell = i_load / (load_free_cells.len() as f64);
        for cell in load_free_cells {
            rhs_a[cell] += i_per_cell;
        }
        applied_current_a += i_load;
        resolved_sink_indices.push(idx);
    }

    if !any_reachable_sink {
        return None;
    }

    sink_cells.sort_unstable();
    sink_cells.dedup();

    let mut diag_g = vec![0.0_f64; total];
    for iy in 0..ny {
        for ix in 0..nx {
            let cell = iy * nx + ix;
            if mask[cell] == 0 {
                continue;
            }
            let mut sum_g = 0.0_f64;
            if ix > 0 && mask[cell - 1] != 0 {
                sum_g += gx_s;
            }
            if ix + 1 < nx && mask[cell + 1] != 0 {
                sum_g += gx_s;
            }
            if iy > 0 && mask[cell - nx] != 0 {
                sum_g += gy_s;
            }
            if iy + 1 < ny && mask[cell + nx] != 0 {
                sum_g += gy_s;
            }
            diag_g[cell] = sum_g.max(1e-18);
        }
    }

    let bounds_nm = [point_mm_to_nm(bounds.min), point_mm_to_nm(bounds.max)];

    Some(DcGridSystem {
        bounds_mm: [bounds.min, bounds.max],
        bounds_nm,
        nx,
        ny,
        dx_mm: dx,
        dy_mm: dy,
        gx_s,
        gy_s,
        foil_thickness_mm: req.foil_thickness_mm,
        sheet_resistance_ohm_per_sq: r_sq,
        mask,
        is_dirichlet,
        dirichlet_v,
        diag_g,
        rhs_a,
        source_cells,
        sink_cells,
        total_copper_cells: n,
        applied_current_a,
        resolved_source_indices,
        resolved_sink_indices,
        unresolved_loads,
    })
}

/// Solve both summary [`DcDropResult`] and full-grid [`DcDropField`] over masked
/// copper `regions` using the pure-Rust [`CpuPdnGridBackend`].
pub fn solve_dc_drop_field(req: &DcDropRequest) -> Option<(DcDropResult, DcDropField)> {
    let backend = CpuPdnGridBackend;
    solve_dc_drop_field_with_backend(req, &backend)
}

/// Solve both summary [`DcDropResult`] and full-grid [`DcDropField`] over masked
/// copper `regions` using a caller-supplied [`PdnGridBackend`] (CPU or GPU).
pub fn solve_dc_drop_field_with_backend(
    req: &DcDropRequest,
    backend: &dyn PdnGridBackend,
) -> Option<(DcDropResult, DcDropField)> {
    let system = build_dc_grid_system(req)?;
    let solution = backend.solve_grid(&system);
    assemble_dc_drop_field(req, &system, &solution)
}

/// Convert a solved [`DcGridSystem`] + [`PdnGridSolution`] into the paired
/// [`DcDropResult`] summary and dense [`DcDropField`] arrays.
pub fn assemble_dc_drop_field(
    req: &DcDropRequest,
    system: &DcGridSystem,
    solution: &PdnGridSolution,
) -> Option<(DcDropResult, DcDropField)> {
    let nx = system.nx;
    let ny = system.ny;
    let total = nx * ny;
    if solution.voltage_v.len() != total || system.sink_cells.is_empty() {
        return None;
    }

    let rel_res = relative_residual(system, &solution.voltage_v);
    let converged = solution.converged && rel_res.is_finite() && rel_res <= PDN_RESIDUAL_TOL;

    let applied_i = system.applied_current_a;
    let r_plane_ohm = if applied_i > 0.0 {
        // Power dissipated in the plane P = sum_cell rhs_a[cell] * V[cell];
        // effective current-weighted drop V_eff = P / I_applied, R_plane = V_eff / I_applied.
        let power_w: f64 = system
            .rhs_a
            .iter()
            .zip(solution.voltage_v.iter())
            .filter(|&(&i, _)| i > 0.0)
            .map(|(&i, &v)| i * v)
            .sum();
        let v_eff = (power_w / applied_i).max(0.0);
        (v_eff / applied_i).max(0.0)
    } else {
        0.0
    };

    let r_sq = system.sheet_resistance_ohm_per_sq;
    let r_src_spokes =
        contacts_spoke_resistance_indexed(&req.sources, &system.resolved_source_indices, r_sq);
    let r_snk_spokes =
        contacts_spoke_resistance_indexed(&req.sinks, &system.resolved_sink_indices, r_sq);
    let r_spokes_ohm = r_src_spokes + r_snk_spokes;

    let r_vias_ohm = req
        .via_barrels
        .map_or(0.0, |vb| vb.resistance_ohm(req.resistivity_ohm_mm));

    let r_eq_ohm = r_plane_ohm + r_spokes_ohm + r_vias_ohm;
    let delta_v_v = applied_i * r_eq_ohm;

    let mut voltage_f32 = vec![0.0_f32; total];
    let mut j_f32 = vec![0.0_f32; total];
    let mut v_min = f32::INFINITY;
    let mut v_max = f32::NEG_INFINITY;
    let mut j_max_f64 = 0.0_f64;
    let mut best_pt = [
        0.5 * (system.bounds_mm[0][0] + system.bounds_mm[1][0]),
        0.5 * (system.bounds_mm[0][1] + system.bounds_mm[1][1]),
    ];

    for iy in 0..ny {
        for ix in 0..nx {
            let cell = iy * nx + ix;
            if system.mask[cell] == 0 {
                continue;
            }
            let vu = solution.voltage_v[cell];
            let vf = if vu.is_finite() { vu as f32 } else { 0.0 };
            voltage_f32[cell] = vf;
            v_min = v_min.min(vf);
            v_max = v_max.max(vf);

            let mut jx_sum = 0.0_f64;
            let mut jx_cnt = 0usize;
            if ix > 0 && system.mask[cell - 1] != 0 {
                let i_edge = system.gx_s * (vu - solution.voltage_v[cell - 1]);
                jx_sum += i_edge / (system.dy_mm * system.foil_thickness_mm);
                jx_cnt += 1;
            }
            if ix + 1 < nx && system.mask[cell + 1] != 0 {
                let i_edge = system.gx_s * (solution.voltage_v[cell + 1] - vu);
                jx_sum += i_edge / (system.dy_mm * system.foil_thickness_mm);
                jx_cnt += 1;
            }
            let mut jy_sum = 0.0_f64;
            let mut jy_cnt = 0usize;
            if iy > 0 && system.mask[cell - nx] != 0 {
                let i_edge = system.gy_s * (vu - solution.voltage_v[cell - nx]);
                jy_sum += i_edge / (system.dx_mm * system.foil_thickness_mm);
                jy_cnt += 1;
            }
            if iy + 1 < ny && system.mask[cell + nx] != 0 {
                let i_edge = system.gy_s * (solution.voltage_v[cell + nx] - vu);
                jy_sum += i_edge / (system.dx_mm * system.foil_thickness_mm);
                jy_cnt += 1;
            }
            let jx = if jx_cnt > 0 {
                jx_sum / (jx_cnt as f64)
            } else {
                0.0
            };
            let jy = if jy_cnt > 0 {
                jy_sum / (jy_cnt as f64)
            } else {
                0.0
            };
            let j_mag = jx.hypot(jy);
            let jf = if j_mag.is_finite() { j_mag as f32 } else { 0.0 };
            j_f32[cell] = jf;
            if j_mag > j_max_f64 {
                j_max_f64 = j_mag;
                best_pt = [
                    system.bounds_mm[0][0] + (ix as f64 + 0.5) * system.dx_mm,
                    system.bounds_mm[0][1] + (iy as f64 + 0.5) * system.dy_mm,
                ];
            }
        }
    }

    if !v_min.is_finite() {
        v_min = 0.0;
    }
    if !v_max.is_finite() {
        v_max = 0.0;
    }

    let hotspot = point_mm_to_nm(best_pt);

    let result = DcDropResult {
        r_eq_ohm,
        r_plane_ohm,
        r_spokes_ohm,
        r_vias_ohm,
        delta_v_v,
        hotspot,
        j_max_a_per_mm2: j_max_f64,
        grid_nx: nx,
        grid_ny: ny,
        active_cells: system.total_copper_cells,
        iterations: solution.iterations,
        converged,
        relative_residual: rel_res,
        applied_current_a: applied_i,
        unresolved_loads: system.unresolved_loads.clone(),
    };
    let field = DcDropField {
        bounds_nm: system.bounds_nm,
        nx,
        ny,
        voltage_v: voltage_f32,
        current_density_a_per_mm2: j_f32,
        mask: system.mask.clone(),
        v_min,
        v_max,
        j_max: j_max_f64 as f32,
    };
    Some((result, field))
}

/// Solve DC resistance, voltage drop, and current-density hotspot over masked
/// copper `regions` using the shared [`build_dc_grid_system`] + [`CpuPdnGridBackend`]
/// pipeline.
pub fn solve_dc_drop(req: &DcDropRequest) -> Option<DcDropResult> {
    let (result, _field) = solve_dc_drop_field(req)?;
    Some(result)
}

/// Convenience helper for solving a `PlanArea` polygon (single outer CCW ring)
/// or computed `Fill` regions with default grid sizing.
pub fn solve_polygon_dc_drop(
    outer_ring: Vec<Point>,
    holes: Vec<Vec<Point>>,
    foil_thickness_mm: f64,
    sources: Vec<DcContact>,
    sinks: Vec<DcContact>,
    current_a: f64,
    via_barrels: Option<ViaBarrelSpec>,
) -> Option<DcDropResult> {
    let mut region = Vec::with_capacity(1 + holes.len());
    region.push(outer_ring);
    region.extend(holes);
    solve_dc_drop(&DcDropRequest {
        regions: vec![region],
        foil_thickness_mm,
        resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
        sources,
        sinks,
        current_a,
        via_barrels,
        max_grid_axis: DEFAULT_MAX_GRID_AXIS,
    })
}

/// Discover power and ground rails in deterministic display priority:
/// 1. Explicit floorplan power rail plans (`project.floorplan.power`)
/// 2. Nets with copper fills (`project.fills`)
/// 3. Nets whose names match standard power/ground conventions (`GND`, `+3V3`, `VBUS_5V`, etc.)
/// 4. Fallback: all remaining project nets so any board always offers a selectable rail.
pub fn discover_power_rails(project: &Project) -> Vec<(Id, String)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    {
        let mut push = |id: Id| {
            if seen.insert(id)
                && let Some(net) = project.net(id)
            {
                out.push((id, net.name.clone()));
            }
        };

        for rail in &project.floorplan.power {
            push(rail.net);
        }
        for fill in &project.fills {
            if let Some(net_id) = fill.net {
                push(net_id);
            }
        }
        for net in &project.nets {
            if looks_like_power_rail(&net.name) {
                push(net.id);
            }
        }
        for track in &project.tracks {
            push(track.net);
        }
    }
    if out.is_empty() {
        for net in &project.nets {
            if seen.insert(net.id) {
                out.push((net.id, net.name.clone()));
            }
        }
    }
    out
}

fn looks_like_power_rail(name: &str) -> bool {
    let u = name.trim().to_ascii_uppercase();
    if u.is_empty() {
        return false;
    }
    u == "GND"
        || u.ends_with("GND")
        || u.starts_with("GND")
        || u.starts_with('+')
        || u.starts_with('-')
        || u.starts_with("VCC")
        || u.starts_with("VDD")
        || u.starts_with("VSS")
        || u.starts_with("VBUS")
        || u.starts_with("VBAT")
        || u.starts_with("VIN")
        || u.starts_with("VSYS")
        || u.starts_with("VOUT")
        || u.starts_with("AVDD")
        || u.starts_with("DVDD")
        || u.starts_with("PVDD")
        || u.starts_with("3V3")
        || u.starts_with("5V")
        || u.starts_with("1V8")
        || u.starts_with("12V")
        || u.starts_with("PWR")
}

/// Resolve the target copper layer for `rail_net` under `copper_model`.
pub fn pick_rail_layer(
    project: &Project,
    rail_net: Id,
    rail_plan: Option<&PowerRailPlan>,
    copper_model: CopperModel,
) -> CopperLayer {
    if let Some(fill) = project.fills.iter().find(|f| {
        f.net == Some(rail_net) && f.computed.as_ref().is_some_and(|c| !c.regions.is_empty())
    }) {
        return fill.layer;
    }

    if copper_model == CopperModel::ActualCopper
        && let Some(layer) = dominant_track_layer(project, rail_net)
    {
        return layer;
    }

    if let Some(plan) = rail_plan {
        for branch in &plan.branches {
            match branch.carrier {
                PowerCarrier::Plane { layer } => return layer,
                PowerCarrier::Track { layer, .. } => return layer,
                PowerCarrier::Pour { .. } => {}
            }
        }
    }

    if let Some(layer) = dominant_track_layer(project, rail_net) {
        return layer;
    }

    CopperLayer::Top
}

fn dominant_track_layer(project: &Project, rail_net: Id) -> Option<CopperLayer> {
    let stack = project.stackup.layers();
    let mut best: Option<(CopperLayer, usize, usize)> = None;
    for (rank, &layer) in stack.iter().enumerate() {
        let count = project
            .tracks
            .iter()
            .filter(|t| t.net == rail_net && t.layer == layer)
            .count();
        if count == 0 {
            continue;
        }
        let replace = match best {
            None => true,
            Some((_, best_count, best_rank)) => {
                count > best_count || (count == best_count && rank < best_rank)
            }
        };
        if replace {
            best = Some((layer, count, rank));
        }
    }
    best.map(|(layer, _, _)| layer)
}

/// Resolve copper foil thickness on `layer` from `project.stackup`, falling
/// back to [`DEFAULT_FOIL_THICKNESS_MM`] (35 µm / 1 oz) if unavailable.
pub fn stackup_foil_thickness_mm(project: &Project, layer: CopperLayer) -> f64 {
    const MIN_FOIL_THICKNESS_MM: f64 = 0.005;
    project
        .stackup
        .copper_span(layer)
        .map(|(a, b)| (b - a).abs())
        .filter(|t| t.is_finite() && *t >= MIN_FOIL_THICKNESS_MM)
        .unwrap_or(DEFAULT_FOIL_THICKNESS_MM)
}

/// Build an authoritative [`RailPdnModel`] for `rail_net` on `project`.
///
/// - Under [`CopperModel::ActualCopper`]: uses ONLY computed fills plus
///   polygonized routed tracks, pads, and vias on the target layer. Refuses
///   unrouted/unpoured rails rather than silently substituting the board outline.
/// - Under [`CopperModel::HypotheticalPlane`]: uses the board outline minus
///   cutouts and records `assumptions.copper_model = HypotheticalPlane` (plus
///   `synthetic_contacts` if bounding-box contacts were needed).
pub fn build_rail_pdn_model(
    project: &Project,
    rail_net: Id,
    copper_model: CopperModel,
    target_layer_override: Option<CopperLayer>,
    max_grid_axis: usize,
) -> Result<RailPdnModel, RailPdnError> {
    let rail_name = project
        .net(rail_net)
        .map(|n| n.name.clone())
        .ok_or(RailPdnError::NetNotFound)?;
    let rail_plan = project.floorplan.power.iter().find(|r| r.net == rail_net);
    let layer = target_layer_override
        .unwrap_or_else(|| pick_rail_layer(project, rail_net, rail_plan, copper_model));

    let mut regions: Vec<Region> = Vec::new();
    let mut has_pours = false;
    let mut has_tracks = false;
    let mut min_track_width_mm: Option<f64> = None;

    match copper_model {
        CopperModel::ActualCopper => {
            for fill in &project.fills {
                if fill.layer == layer
                    && fill.net == Some(rail_net)
                    && let Some(computed) = &fill.computed
                {
                    for r in &computed.regions {
                        let outer: Vec<Point> = r.outer.iter().map(|p| p.to_mm_f64()).collect();
                        if outer.len() >= 3 {
                            let mut rings = Vec::with_capacity(1 + r.holes.len());
                            rings.push(outer);
                            rings.extend(
                                r.holes
                                    .iter()
                                    .map(|h| h.iter().map(|p| p.to_mm_f64()).collect()),
                            );
                            regions.push(rings);
                            has_pours = true;
                        }
                    }
                }
            }

            for track in &project.tracks {
                if track.layer == layer && track.net == rail_net {
                    let w = track.width_mm();
                    if w.is_finite() && w > 0.0 {
                        let ring = CopperRing::of_track(track).ring;
                        if ring.len() >= 3 {
                            regions.push(vec![ring]);
                            has_tracks = true;
                            min_track_width_mm =
                                Some(min_track_width_mm.map_or(w, |cur| cur.min(w)));
                        }
                    }
                }
            }

            if !has_pours && !has_tracks {
                return Err(RailPdnError::NoCopperOnLayer { rail_name, layer });
            }

            // Include same-net pads and vias on `layer` so terminal contacts sit on
            // exact copper land geometry when coupled to tracks or fills.
            let stack_layers = project.stackup.layers();
            for pad in super::pads(project) {
                if pad.net == rail_net && pad.on(layer) {
                    let ring = CopperRing::of_pad(&pad).ring;
                    if ring.len() >= 3 {
                        regions.push(vec![ring]);
                    }
                }
            }
            for via in &project.vias {
                if via.net == rail_net && via.on(layer, &stack_layers) {
                    let ring = CopperRing::of_via(via).ring;
                    if ring.len() >= 3 {
                        regions.push(vec![ring]);
                    }
                }
            }
        }
        CopperModel::HypotheticalPlane => {
            let board = project.board();
            let outer = flatten(&board.outer, OUTLINE_FLATTEN_MM);
            if outer.len() >= 3 {
                let mut rings = vec![outer];
                for cutout in &board.cutouts {
                    let hole = flatten(&cutout.outline, OUTLINE_FLATTEN_MM);
                    if hole.len() >= 3 {
                        rings.push(hole);
                    }
                }
                regions.push(rings);
            }
            if regions.is_empty() {
                return Err(RailPdnError::NoBoardOutline { rail_name });
            }
        }
    }

    let foil_mm = stackup_foil_thickness_mm(project, layer);
    let (sources, sinks, current_a, is_reference_current, inferred_contacts, synthetic_contacts) =
        resolve_rail_contacts_and_current(
            project,
            rail_net,
            layer,
            rail_plan,
            copper_model,
            &regions,
        );

    if sources.is_empty() || sinks.is_empty() {
        return Err(RailPdnError::MissingContacts { rail_name, layer });
    }

    // For trace-only copper models, raise grid resolution (within `MAX_PDN_GRID_AXIS`)
    // when needed so narrow routed traces have at least two cells across their width.
    let mut effective_max_axis = max_grid_axis.clamp(MIN_GRID_AXIS, MAX_PDN_GRID_AXIS);
    if has_tracks
        && !has_pours
        && let Some(min_w) = min_track_width_mm
        && let Some(bounds) = regions_bounds(&regions)
    {
        let major = (bounds.max[0] - bounds.min[0]).max(bounds.max[1] - bounds.min[1]);
        let target_pitch = (min_w * 0.5).max(0.05);
        let needed_axis = (major / target_pitch).ceil() as usize;
        effective_max_axis = effective_max_axis.max(needed_axis).min(MAX_PDN_GRID_AXIS);
    }

    let request = DcDropRequest {
        regions,
        foil_thickness_mm: foil_mm,
        resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
        sources,
        sinks,
        current_a,
        via_barrels: None,
        max_grid_axis: effective_max_axis,
    };

    Ok(RailPdnModel {
        rail_net,
        rail_name,
        layer,
        request,
        assumptions: RailPdnAssumptions {
            copper_model,
            has_pours,
            has_tracks,
            is_reference_current,
            inferred_contacts,
            synthetic_contacts,
        },
    })
}

#[allow(clippy::type_complexity)]
fn resolve_rail_contacts_and_current(
    project: &Project,
    rail_net: Id,
    layer: CopperLayer,
    rail_plan: Option<&PowerRailPlan>,
    copper_model: CopperModel,
    regions: &[Region],
) -> (Vec<DcContact>, Vec<DcContact>, f64, bool, bool, bool) {
    let mut sources = Vec::new();
    let mut sinks = Vec::new();
    let mut explicit_load_current_a = 0.0_f64;
    let mut any_explicit_load_current = false;
    let mut inferred_contacts = false;
    let mut synthetic_contacts = false;

    let all_pads = super::pads(project);
    let net_pads: Vec<_> = all_pads.into_iter().filter(|p| p.net == rail_net).collect();

    let instance_contacts = |inst_id: Id| -> Vec<(Point, f64)> {
        let on_layer: Vec<_> = net_pads
            .iter()
            .filter(|p| p.instance == inst_id && p.on(layer))
            .map(|p| (p.position, (0.5 * p.size[0].max(p.size[1])).max(0.25)))
            .collect();
        if !on_layer.is_empty() {
            return on_layer;
        }
        let any_layer: Vec<_> = net_pads
            .iter()
            .filter(|p| p.instance == inst_id)
            .map(|p| (p.position, (0.5 * p.size[0].max(p.size[1])).max(0.25)))
            .collect();
        if !any_layer.is_empty() {
            return any_layer;
        }
        placement_pos(project, inst_id)
            .map(|pos| vec![(pos, 0.8)])
            .unwrap_or_default()
    };

    if let Some(plan) = rail_plan {
        for load in &plan.loads {
            let label = project
                .instance(load.instance)
                .map(|i| i.designator.clone())
                .unwrap_or_else(|| format!("inst#{}", load.instance));
            let load_current_a = load
                .current_ua
                .filter(|&ua| ua > 0)
                .map(|ua| f64::from(ua) / 1_000_000.0);
            if let Some(i_a) = load_current_a {
                explicit_load_current_a += i_a;
                any_explicit_load_current = true;
            }
            let pts = instance_contacts(load.instance);
            if pts.is_empty() {
                continue;
            }
            let split_current = load_current_a.map(|i| i / (pts.len() as f64));
            for (pos, radius_mm) in pts {
                sinks.push(DcContact {
                    label: Some(label.clone()),
                    position: pos,
                    radius_mm,
                    current_a: split_current,
                    unknown_current: load.current_ua.is_none(),
                    thermal_spokes: None,
                });
            }
        }

        if let Some(src_inst) = plan.source_instance {
            let label = project
                .instance(src_inst)
                .map(|i| i.designator.clone())
                .unwrap_or_else(|| format!("inst#{}", src_inst));
            for (pos, radius_mm) in instance_contacts(src_inst) {
                sources.push(DcContact {
                    label: Some(label.clone()),
                    position: pos,
                    radius_mm: radius_mm.max(0.4),
                    current_a: None,
                    unknown_current: false,
                    thermal_spokes: None,
                });
            }
        }
    }

    // Fall back to actual world pads connected to `rail_net` when floorplan
    // entries are absent.
    if sources.is_empty() || sinks.is_empty() {
        let mut sorted_pads: Vec<(Id, Point, f64)> = net_pads
            .iter()
            .filter(|p| p.on(layer))
            .map(|p| {
                (
                    p.instance,
                    p.position,
                    (0.5 * p.size[0].max(p.size[1])).max(0.25),
                )
            })
            .collect();
        if sorted_pads.len() < 2 {
            sorted_pads = net_pads
                .iter()
                .map(|p| {
                    (
                        p.instance,
                        p.position,
                        (0.5 * p.size[0].max(p.size[1])).max(0.25),
                    )
                })
                .collect();
        }
        sorted_pads.sort_by(|(ia, pa, _), (ib, pb, _)| {
            let rank = |id: Id| -> u8 {
                let d = project
                    .instance(id)
                    .map_or("", |inst| inst.designator.as_str());
                if d.starts_with('J') || d.starts_with('P') {
                    0
                } else if d.starts_with('U') || d.starts_with("VR") {
                    1
                } else {
                    2
                }
            };
            rank(*ia)
                .cmp(&rank(*ib))
                .then_with(|| pa[0].total_cmp(&pb[0]))
                .then_with(|| pa[1].total_cmp(&pb[1]))
        });

        if sources.is_empty()
            && let Some((inst_id, src_pos, r)) = sorted_pads.first().copied()
        {
            inferred_contacts = true;
            let label = project.instance(inst_id).map(|i| i.designator.clone());
            sources.push(DcContact {
                label,
                position: src_pos,
                radius_mm: r.max(0.4),
                current_a: None,
                unknown_current: false,
                thermal_spokes: None,
            });
        }
        if sinks.is_empty() {
            let src_pos = sources.first().map(|c| c.position);
            for &(inst_id, pos, r) in sorted_pads.iter().skip(1) {
                let far_enough = src_pos.is_none_or(|s| distance(pos, s) > 0.25);
                if far_enough {
                    inferred_contacts = true;
                    let label = project.instance(inst_id).map(|i| i.designator.clone());
                    sinks.push(DcContact {
                        label,
                        position: pos,
                        radius_mm: r.max(0.35),
                        current_a: None,
                        unknown_current: false,
                        thermal_spokes: None,
                    });
                }
            }
        }
    }

    // Synthetic bounding-box reference contacts are permitted ONLY in opt-in
    // HypotheticalPlane planning mode.
    if copper_model == CopperModel::HypotheticalPlane && (sources.is_empty() || sinks.is_empty()) {
        let bounds = regions_bounds(regions).unwrap_or(Bounds {
            min: [0.0, 0.0],
            max: [40.0, 30.0],
        });
        let cy = 0.5 * (bounds.min[1] + bounds.max[1]);
        let dx = (bounds.max[0] - bounds.min[0]).max(1.0);
        if sources.is_empty() {
            synthetic_contacts = true;
            sources.push(DcContact {
                label: Some("ref-source".into()),
                position: [bounds.min[0] + 0.15 * dx, cy],
                radius_mm: 0.9,
                current_a: None,
                unknown_current: false,
                thermal_spokes: None,
            });
        }
        if sinks.is_empty() {
            synthetic_contacts = true;
            sinks.push(DcContact {
                label: Some("ref-load".into()),
                position: [bounds.max[0] - 0.15 * dx, cy],
                radius_mm: 0.9,
                current_a: None,
                unknown_current: false,
                thermal_spokes: None,
            });
        }
    }

    let branch_current_ua: u64 = rail_plan.map_or(0, |plan| {
        plan.branches
            .iter()
            .filter_map(|b| b.current_ua)
            .fold(0u64, |acc, ua| acc.saturating_add(u64::from(ua)))
    });

    let (current_a, is_ref) = if any_explicit_load_current {
        (explicit_load_current_a, false)
    } else if branch_current_ua > 0 {
        for s in &mut sinks {
            s.unknown_current = false;
        }
        ((branch_current_ua as f64) / 1_000_000.0, false)
    } else if rail_plan.is_some_and(|p| !p.loads.is_empty()) {
        // Power plan declares loads but none have currents: keep them explicitly
        // marked `unknown_current` so unresolved loads are reported faithfully.
        (0.0, false)
    } else {
        (NOMINAL_REF_CURRENT_A, true)
    };

    (
        sources,
        sinks,
        current_a,
        is_ref,
        inferred_contacts,
        synthetic_contacts,
    )
}

fn placement_pos(project: &Project, instance: Id) -> Option<Point> {
    project
        .placements
        .iter()
        .find(|p| p.instance == instance)
        .map(|p| p.position_mm())
}

fn point_mm_to_nm(p: Point) -> PointNm {
    PointNm::new(
        Nm::from_mm_f64_rounded(p[0]).unwrap_or(Nm::ZERO),
        Nm::from_mm_f64_rounded(p[1]).unwrap_or(Nm::ZERO),
    )
}

/// Deterministic Jacobi-preconditioned Conjugate Gradient solver for symmetric
/// positive-definite matrix `A x = b`, where `A_ii = diag[i]` and off-diagonal
/// entries are `A_ij = -g` stored in `rows[i]`.
fn jacobi_pcg(
    diag: &[f64],
    rows: &[Vec<(usize, f64)>],
    b: &[f64],
    max_iters: usize,
    rel_tol: f64,
) -> (Vec<f64>, usize, bool) {
    let m = diag.len();
    let mut x = vec![0.0_f64; m];
    let mut r = b.to_vec();
    let b_norm = dot(&r, &r).sqrt();
    if b_norm <= 1e-30 {
        return (x, 0, true);
    }
    let tol = (rel_tol * b_norm).max(1e-24);

    let mut z: Vec<f64> = (0..m).map(|i| r[i] / diag[i]).collect();
    let mut p = z.clone();
    let mut rz = dot(&r, &z);
    let mut ap = vec![0.0_f64; m];

    for iter in 1..=max_iters {
        // ap = A * p
        for i in 0..m {
            let mut acc = diag[i] * p[i];
            for &(j, g) in &rows[i] {
                acc -= g * p[j];
            }
            ap[i] = acc;
        }
        let pap = dot(&p, &ap);
        if !pap.is_finite() || pap <= 1e-30 {
            let r_norm = dot(&r, &r).sqrt();
            return (x, iter, r_norm <= tol);
        }
        let alpha = rz / pap;
        for i in 0..m {
            x[i] += alpha * p[i];
            r[i] -= alpha * ap[i];
        }
        let r_norm = dot(&r, &r).sqrt();
        if r_norm <= tol {
            return (x, iter, true);
        }
        for i in 0..m {
            z[i] = r[i] / diag[i];
        }
        let rz_new = dot(&r, &z);
        if !rz_new.is_finite() || rz.abs() <= 1e-30 {
            return (x, iter, false);
        }
        let beta = rz_new / rz;
        for i in 0..m {
            p[i] = z[i] + beta * p[i];
        }
        rz = rz_new;
    }

    (x, max_iters, false)
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum()
}

fn regions_bounds(regions: &[Region]) -> Option<Bounds> {
    let mut min = [f64::INFINITY; 2];
    let mut max = [f64::NEG_INFINITY; 2];
    let mut any = false;
    for region in regions {
        for ring in region {
            for &p in ring {
                if p[0].is_finite() && p[1].is_finite() {
                    min[0] = min[0].min(p[0]);
                    min[1] = min[1].min(p[1]);
                    max[0] = max[0].max(p[0]);
                    max[1] = max[1].max(p[1]);
                    any = true;
                }
            }
        }
    }
    any.then_some(Bounds { min, max })
}

/// Map a single contact `c` onto active copper nodes strictly within
/// `distance(cell_center, c.position) <= c.radius_mm + grid_pitch` (never
/// unbounded snapping across the board).
fn map_contact_to_nodes_bounded(
    c: &DcContact,
    bounds: &Bounds,
    nx: usize,
    ny: usize,
    dx: f64,
    dy: f64,
    cell_to_node: &[Option<usize>],
) -> Vec<usize> {
    if !c.position[0].is_finite() || !c.position[1].is_finite() {
        return Vec::new();
    }
    let r = c.radius_mm.max(0.0);
    let grid_pitch = dx.max(dy);
    let max_snap_dist = r + grid_pitch;
    let primary_dist = r + 0.5 * dx.hypot(dy);

    let min_x = c.position[0] - max_snap_dist;
    let max_x = c.position[0] + max_snap_dist;
    let min_y = c.position[1] - max_snap_dist;
    let max_y = c.position[1] + max_snap_dist;

    if max_x < bounds.min[0]
        || min_x > bounds.max[0]
        || max_y < bounds.min[1]
        || min_y > bounds.max[1]
    {
        return Vec::new();
    }

    let ix0 = (((min_x - bounds.min[0]) / dx).floor() as isize).clamp(0, nx as isize - 1) as usize;
    let ix1 = (((max_x - bounds.min[0]) / dx).ceil() as isize).clamp(0, nx as isize - 1) as usize;
    let iy0 = (((min_y - bounds.min[1]) / dy).floor() as isize).clamp(0, ny as isize - 1) as usize;
    let iy1 = (((max_y - bounds.min[1]) / dy).ceil() as isize).clamp(0, ny as isize - 1) as usize;

    let mut nodes = Vec::new();
    let mut nearest_within_snap: Option<(f64, usize)> = None;

    for iy in iy0..=iy1 {
        let cy = bounds.min[1] + (iy as f64 + 0.5) * dy;
        for ix in ix0..=ix1 {
            let cx = bounds.min[0] + (ix as f64 + 0.5) * dx;
            let Some(nid) = cell_to_node[iy * nx + ix] else {
                continue;
            };
            let d = distance([cx, cy], c.position);
            if d <= primary_dist {
                nodes.push(nid);
            }
            if d <= max_snap_dist {
                let replace = match nearest_within_snap {
                    None => true,
                    Some((best_d, best_id)) => d.total_cmp(&best_d).then(nid.cmp(&best_id)).is_lt(),
                };
                if replace {
                    nearest_within_snap = Some((d, nid));
                }
            }
        }
    }

    if nodes.is_empty()
        && let Some((_, nid)) = nearest_within_snap
    {
        nodes.push(nid);
    }

    nodes.sort_unstable();
    nodes.dedup();
    nodes
}

fn contacts_spoke_resistance_indexed(contacts: &[DcContact], indices: &[usize], r_sq: f64) -> f64 {
    let mut g_total = 0.0_f64;
    let mut any_spokes = false;
    for &idx in indices {
        let Some(c) = contacts.get(idx) else {
            continue;
        };
        if let Some((count, width_mm, len_mm)) = c.thermal_spokes
            && count > 0
            && width_mm > 0.0
            && len_mm > 0.0
        {
            any_spokes = true;
            let r_one = r_sq * len_mm / (count as f64 * width_mm);
            g_total += 1.0 / r_one;
        }
    }
    if any_spokes && g_total > 0.0 {
        1.0 / g_total
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Track;

    fn pt_nm(x: f64, y: f64) -> PointNm {
        PointNm::from_mm_f64_rounded([x, y]).unwrap_or_default()
    }

    fn nm(mm: f64) -> Nm {
        Nm::from_mm_f64_rounded(mm).unwrap_or_default()
    }

    /// Analytical verification on a uniform rectangular copper bar of length L,
    /// width W, thickness t: `R_analytic = rho * L / (W * t)` within `< 2%`,
    /// plus uniform current density `J = I / (W * t)`.
    #[test]
    fn rectangular_bar_matches_analytical_resistance_within_2_percent() -> crate::Result<()> {
        let length_mm = 40.0;
        let width_mm = 10.0;
        let foil_mm = 0.035; // 1 oz Cu
        let current_a = 2.0;

        let rect = vec![
            [0.0, 0.0],
            [length_mm, 0.0],
            [length_mm, width_mm],
            [0.0, width_mm],
        ];
        // Full-width bar contacts on left (x=0) and right (x=L) edges.
        let mut sources = Vec::new();
        let mut sinks = Vec::new();
        let n_pts = 20;
        for i in 0..n_pts {
            let y = (i as f64 + 0.5) * width_mm / n_pts as f64;
            sources.push(DcContact::new([0.2, y], 0.3));
            sinks.push(DcContact::new([length_mm - 0.2, y], 0.3));
        }

        let res = solve_dc_drop(&DcDropRequest {
            regions: vec![vec![rect]],
            foil_thickness_mm: foil_mm,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            sources,
            sinks,
            current_a,
            via_barrels: None,
            max_grid_axis: 80,
        })
        .ok_or_else(|| crate::Error::Invalid("dc_drop solve failed on rectangle".into()))?;

        assert!(res.converged, "PCG must converge");
        assert!(res.relative_residual <= PDN_RESIDUAL_TOL);
        assert!(res.unresolved_loads.is_empty());
        // Effective centre-to-centre distance between left/right edge cells is L - dx.
        let dx = length_mm / res.grid_nx as f64;
        let analytic_r = COPPER_RESISTIVITY_OHM_MM * (length_mm - dx) / (width_mm * foil_mm);
        let rel_err = (res.r_eq_ohm - analytic_r).abs() / analytic_r;
        assert!(
            rel_err < 0.02,
            "DC-drop resistance {:.6} Ω vs analytical {:.6} Ω (rel err {:.4} >= 2%)",
            res.r_eq_ohm,
            analytic_r,
            rel_err
        );
        let analytic_dv = current_a * analytic_r;
        assert!((res.delta_v_v - analytic_dv).abs() / analytic_dv < 0.02);

        // Current density matches I / (W * t) closely.
        let analytic_j = current_a / (width_mm * foil_mm);
        assert!(
            (res.j_max_a_per_mm2 - analytic_j).abs() / analytic_j < 0.05,
            "J_max {:.3} vs analytical {:.3} A/mm²",
            res.j_max_a_per_mm2,
            analytic_j
        );
        Ok(())
    }

    #[test]
    fn thermal_spokes_and_via_barrels_add_exact_series_resistance() -> crate::Result<()> {
        let rect = vec![[0.0, 0.0], [20.0, 0.0], [20.0, 10.0], [0.0, 10.0]];
        let foil_mm = 0.035;
        let base = solve_polygon_dc_drop(
            rect.clone(),
            Vec::new(),
            foil_mm,
            vec![DcContact::new([1.0, 5.0], 0.5)],
            vec![DcContact::new([19.0, 5.0], 0.5)],
            1.0,
            None,
        )
        .ok_or_else(|| crate::Error::Invalid("base solve failed".into()))?;

        let mut src_with_spokes = DcContact::new([1.0, 5.0], 0.5);
        src_with_spokes.thermal_spokes = Some((4, 0.25, 0.25));
        let with_extras = solve_polygon_dc_drop(
            rect,
            Vec::new(),
            foil_mm,
            vec![src_with_spokes],
            vec![DcContact::new([19.0, 5.0], 0.5)],
            1.0,
            Some(ViaBarrelSpec {
                count: 2,
                drill_mm: 0.3,
                plating_mm: 0.020,
                span_mm: 1.6,
            }),
        )
        .ok_or_else(|| crate::Error::Invalid("extras solve failed".into()))?;

        assert!(with_extras.r_spokes_ohm > 0.0);
        assert!(with_extras.r_vias_ohm > 0.0);
        assert!(
            (with_extras.r_eq_ohm
                - (base.r_plane_ohm + with_extras.r_spokes_ohm + with_extras.r_vias_ohm))
                .abs()
                < 1e-12
        );
        Ok(())
    }

    #[test]
    fn solve_dc_drop_field_matches_analytical_bar_and_emits_valid_field_arrays() -> crate::Result<()>
    {
        let length_mm = 40.0;
        let width_mm = 10.0;
        let foil_mm = 0.035;
        let current_a = 2.0;

        let rect = vec![
            [0.0, 0.0],
            [length_mm, 0.0],
            [length_mm, width_mm],
            [0.0, width_mm],
        ];
        let mut sources = Vec::new();
        let mut sinks = Vec::new();
        let n_pts = 20;
        for i in 0..n_pts {
            let y = (i as f64 + 0.5) * width_mm / n_pts as f64;
            sources.push(DcContact::new([0.2, y], 0.3));
            sinks.push(DcContact::new([length_mm - 0.2, y], 0.3));
        }

        let req = DcDropRequest {
            regions: vec![vec![rect]],
            foil_thickness_mm: foil_mm,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            sources,
            sinks,
            current_a,
            via_barrels: None,
            max_grid_axis: 80,
        };
        let legacy = solve_dc_drop(&req)
            .ok_or_else(|| crate::Error::Invalid("legacy solve_dc_drop failed".into()))?;
        let (res, field) = solve_dc_drop_field(&req)
            .ok_or_else(|| crate::Error::Invalid("solve_dc_drop_field failed".into()))?;

        assert!(res.converged);
        let dx = length_mm / res.grid_nx as f64;
        let analytic_r = COPPER_RESISTIVITY_OHM_MM * (length_mm - dx) / (width_mm * foil_mm);
        let rel_err = (res.r_eq_ohm - analytic_r).abs() / analytic_r;
        assert!(
            rel_err < 0.02,
            "field DC-drop resistance {:.6} Ω vs analytical {:.6} Ω (rel err {:.4} >= 2%)",
            res.r_eq_ohm,
            analytic_r,
            rel_err
        );

        assert_eq!(res, legacy);
        assert_eq!(field.nx, res.grid_nx);
        assert_eq!(field.ny, res.grid_ny);
        let expected_len = field.nx * field.ny;
        assert_eq!(field.voltage_v.len(), expected_len);
        assert_eq!(field.current_density_a_per_mm2.len(), expected_len);
        assert_eq!(field.mask.len(), expected_len);
        assert!(field.mask.iter().all(|&m| m == 1));
        assert!(field.v_min.is_finite() && field.v_max.is_finite() && field.j_max.is_finite());
        assert!(field.v_min <= field.v_max);
        assert!((f64::from(field.j_max) - res.j_max_a_per_mm2).abs() < 1e-4);
        assert!(field.bounds_nm[1].x_nm > field.bounds_nm[0].x_nm);
        assert!(field.bounds_nm[1].y_nm > field.bounds_nm[0].y_nm);

        let mut fine_req = req.clone();
        fine_req.max_grid_axis = 256;
        let fine_sys = build_dc_grid_system(&fine_req)
            .ok_or_else(|| crate::Error::Invalid("fine grid system build failed".into()))?;
        assert_eq!(fine_sys.nx, 256);
        assert_eq!(fine_sys.mask.len(), fine_sys.nx * fine_sys.ny);
        assert_eq!(fine_sys.diag_g.len(), fine_sys.nx * fine_sys.ny);
        assert_eq!(fine_sys.rhs_a.len(), fine_sys.nx * fine_sys.ny);
        assert_eq!(fine_sys.is_dirichlet.len(), fine_sys.nx * fine_sys.ny);

        let backend = CpuPdnGridBackend;
        let (res2, field2) = solve_dc_drop_field_with_backend(&req, &backend)
            .ok_or_else(|| crate::Error::Invalid("with_backend failed".into()))?;
        assert_eq!(res, res2);
        assert_eq!(field, field2);
        Ok(())
    }

    /// C1 regression: 96x8 uniform sheet (`R_sq = 0.5 mΩ/sq`, `1 A`, exact
    /// discrete drop = `5.9375 mV`) must converge to within `< 1%` and verify
    /// `relative_residual <= PDN_RESIDUAL_TOL`.
    #[test]
    fn c1_analytic_96x8_sheet_converges_within_1_percent() -> crate::Result<()> {
        let nx = 96usize;
        let ny = 8usize;
        let total = nx * ny;
        let r_sq = 0.0005_f64;
        let g = 1.0 / r_sq;
        let mut is_dirichlet = vec![0u8; total];
        let mut rhs_a = vec![0.0_f64; total];
        let mut source_cells = Vec::new();
        let mut sink_cells = Vec::new();
        for row in 0..ny {
            let src = row * nx;
            let snk = row * nx + (nx - 1);
            is_dirichlet[src] = 1;
            rhs_a[snk] = 1.0 / (ny as f64);
            source_cells.push(src);
            sink_cells.push(snk);
        }
        let mut diag_g = vec![0.0_f64; total];
        for iy in 0..ny {
            for ix in 0..nx {
                let mut deg = 0.0;
                if ix > 0 {
                    deg += g;
                }
                if ix + 1 < nx {
                    deg += g;
                }
                if iy > 0 {
                    deg += g;
                }
                if iy + 1 < ny {
                    deg += g;
                }
                diag_g[iy * nx + ix] = deg;
            }
        }
        let system = DcGridSystem {
            bounds_mm: [[0.0, 0.0], [nx as f64, ny as f64]],
            bounds_nm: [pt_nm(0.0, 0.0), pt_nm(nx as f64, ny as f64)],
            nx,
            ny,
            dx_mm: 1.0,
            dy_mm: 1.0,
            gx_s: g,
            gy_s: g,
            foil_thickness_mm: 0.035,
            sheet_resistance_ohm_per_sq: r_sq,
            mask: vec![1u8; total],
            is_dirichlet,
            dirichlet_v: vec![0.0; total],
            diag_g,
            rhs_a,
            source_cells,
            sink_cells,
            total_copper_cells: total,
            applied_current_a: 1.0,
            resolved_source_indices: vec![0],
            resolved_sink_indices: vec![0],
            unresolved_loads: Vec::new(),
        };

        let sol = CpuPdnGridBackend.solve_grid(&system);
        assert!(sol.converged, "96x8 sheet must converge");
        let res = relative_residual(&system, &sol.voltage_v);
        assert!(
            res <= PDN_RESIDUAL_TOL,
            "verified residual {res:.3e} must be <= {PDN_RESIDUAL_TOL:.3e}"
        );
        let max_mv = sol.voltage_v.iter().copied().fold(0.0_f64, f64::max) * 1000.0;
        let exact_mv = 1000.0 * r_sq * ((nx - 1) as f64) / (ny as f64); // 5.9375 mV
        let rel_err = (max_mv - exact_mv).abs() / exact_mv;
        assert!(
            rel_err < 0.01,
            "96x8 max drop {max_mv:.6} mV vs exact {exact_mv:.6} mV (rel_err={rel_err:.4})"
        );
        Ok(())
    }

    /// C2 regression: trace-only power rail must (a) scale drop inversely with
    /// trace width, (b) refuse / report disconnected when broken in the middle,
    /// and (c) never silently substitute the full board outline in ActualCopper.
    #[test]
    fn c2_trace_only_rail_scales_with_width_and_detects_open_circuit() -> crate::Result<()> {
        let make_project = |tracks: Vec<Track>| -> crate::Result<(Project, Id)> {
            let engine = crate::Engine::demo()?;
            let mut project = engine.project().clone();
            let rail_net = project
                .nets
                .iter()
                .find(|n| n.terminals.len() >= 2)
                .map(|n| n.id)
                .ok_or_else(|| crate::Error::Invalid("demo missing 2-pad net".into()))?;
            project.fills.clear();
            project.tracks = tracks
                .into_iter()
                .map(|mut t| {
                    t.net = rail_net;
                    t
                })
                .collect();
            Ok((project, rail_net))
        };

        // 0. Unrouted rail in ActualCopper refuses instead of fabricating a plane.
        let (unrouted, rail_net) = make_project(Vec::new())?;
        assert!(matches!(
            build_rail_pdn_model(&unrouted, rail_net, CopperModel::ActualCopper, None, 96),
            Err(RailPdnError::NoCopperOnLayer { .. })
        ));
        // Opt-in HypotheticalPlane succeeds and flags itself explicitly.
        let hypo = build_rail_pdn_model(
            &unrouted,
            rail_net,
            CopperModel::HypotheticalPlane,
            None,
            96,
        )
        .map_err(|e| crate::Error::Invalid(e.to_string()))?;
        assert_eq!(
            hypo.assumptions.copper_model,
            CopperModel::HypotheticalPlane
        );

        // Locate the two pad positions on the demo net.
        let pads: Vec<_> = crate::layout::pads(&unrouted)
            .into_iter()
            .filter(|p| p.net == rail_net)
            .collect();
        assert!(pads.len() >= 2);
        let p0 = pads[0].position;
        let p1 = pads[1].position;

        // (a) Narrow trace (0.4 mm) vs wide trace (1.6 mm) connecting p0 -> p1.
        let (narrow_proj, _) = make_project(vec![Track {
            id: 5001,
            net: rail_net,
            start: pt_nm(p0[0], p0[1]),
            end: pt_nm(p1[0], p1[1]),
            width_nm: nm(0.4),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        }])?;
        let (wide_proj, _) = make_project(vec![Track {
            id: 5002,
            net: rail_net,
            start: pt_nm(p0[0], p0[1]),
            end: pt_nm(p1[0], p1[1]),
            width_nm: nm(1.6),
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        }])?;

        let narrow_model =
            build_rail_pdn_model(&narrow_proj, rail_net, CopperModel::ActualCopper, None, 96)
                .map_err(|e| crate::Error::Invalid(e.to_string()))?;
        let wide_model =
            build_rail_pdn_model(&wide_proj, rail_net, CopperModel::ActualCopper, None, 96)
                .map_err(|e| crate::Error::Invalid(e.to_string()))?;
        assert!(narrow_model.assumptions.has_tracks && !narrow_model.assumptions.has_pours);

        let narrow_res = solve_dc_drop(&narrow_model.request)
            .ok_or_else(|| crate::Error::Invalid("narrow trace solve failed".into()))?;
        let wide_res = solve_dc_drop(&wide_model.request)
            .ok_or_else(|| crate::Error::Invalid("wide trace solve failed".into()))?;
        assert!(narrow_res.converged && wide_res.converged);
        let ratio = narrow_res.delta_v_v / wide_res.delta_v_v;
        assert!(
            ratio > 2.2,
            "narrow 0.4 mm trace drop ({:.4} mV) must be substantially larger than wide 1.6 mm trace ({:.4} mV), ratio={ratio:.2}",
            narrow_res.delta_v_v * 1000.0,
            wide_res.delta_v_v * 1000.0
        );

        // (b) Broken/open trace with a clear gap in the middle -> must report disconnected (`None`).
        let mid_a = [
            p0[0] + (p1[0] - p0[0]) * 0.30,
            p0[1] + (p1[1] - p0[1]) * 0.30,
        ];
        let mid_b = [
            p0[0] + (p1[0] - p0[0]) * 0.70,
            p0[1] + (p1[1] - p0[1]) * 0.70,
        ];
        let (broken_proj, _) = make_project(vec![
            Track {
                id: 5003,
                net: rail_net,
                start: pt_nm(p0[0], p0[1]),
                end: pt_nm(mid_a[0], mid_a[1]),
                width_nm: nm(0.5),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
            Track {
                id: 5004,
                net: rail_net,
                start: pt_nm(mid_b[0], mid_b[1]),
                end: pt_nm(p1[0], p1[1]),
                width_nm: nm(0.5),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            },
        ])?;
        let broken_model =
            build_rail_pdn_model(&broken_proj, rail_net, CopperModel::ActualCopper, None, 96)
                .map_err(|e| crate::Error::Invalid(e.to_string()))?;
        assert!(
            solve_dc_drop(&broken_model.request).is_none(),
            "open/broken trace must report disconnected rather than a fake full-plane mV value"
        );
        Ok(())
    }

    /// C3 regression: (a) 900 mA vs 100 mA swapped branches flip the drop map;
    /// (b) load on disconnected island is reported unresolved while surviving
    /// island draws ONLY its own current; (c) far off-copper contact is reported
    /// unresolved; (d) `None` load current is reported explicitly.
    #[test]
    fn c3_per_load_currents_disconnected_island_bounded_snap_and_unknown_current()
    -> crate::Result<()> {
        // Symmetric U/fork shape: common trunk on left (x=0..4, y=0..20),
        // top branch (x=4..24, y=14..20), bottom branch (x=4..24, y=0..6).
        let fork = vec![
            [0.0, 0.0],
            [24.0, 0.0],
            [24.0, 6.0],
            [4.0, 6.0],
            [4.0, 14.0],
            [24.0, 14.0],
            [24.0, 20.0],
            [0.0, 20.0],
        ];
        let src = DcContact::new([1.5, 10.0], 0.8);

        // (a) 900 mA on top branch, 100 mA on bottom branch vs swapped.
        let req_a = DcDropRequest {
            regions: vec![vec![fork.clone()]],
            foil_thickness_mm: 0.035,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            sources: vec![src.clone()],
            sinks: vec![
                DcContact::load("U_TOP", [22.5, 17.0], 0.6, Some(0.9)),
                DcContact::load("U_BOT", [22.5, 3.0], 0.6, Some(0.1)),
            ],
            current_a: 0.0,
            via_barrels: None,
            max_grid_axis: 96,
        };
        let req_b = DcDropRequest {
            sinks: vec![
                DcContact::load("U_TOP", [22.5, 17.0], 0.6, Some(0.1)),
                DcContact::load("U_BOT", [22.5, 3.0], 0.6, Some(0.9)),
            ],
            ..req_a.clone()
        };
        let (res_a, field_a) = solve_dc_drop_field(&req_a)
            .ok_or_else(|| crate::Error::Invalid("fork solve A failed".into()))?;
        let (res_b, field_b) = solve_dc_drop_field(&req_b)
            .ok_or_else(|| crate::Error::Invalid("fork solve B failed".into()))?;
        assert!(res_a.converged && res_b.converged);
        assert!((res_a.applied_current_a - 1.0).abs() < 1e-9);
        assert!(res_a.unresolved_loads.is_empty());

        let sample_v = |field: &DcDropField, x_mm: f64, y_mm: f64| -> f32 {
            let min = field.bounds_nm[0].to_mm_f64();
            let max = field.bounds_nm[1].to_mm_f64();
            let ix = (((x_mm - min[0]) / (max[0] - min[0])) * field.nx as f64)
                .floor()
                .clamp(0.0, (field.nx - 1) as f64) as usize;
            let iy = (((y_mm - min[1]) / (max[1] - min[1])) * field.ny as f64)
                .floor()
                .clamp(0.0, (field.ny - 1) as f64) as usize;
            field.voltage_v[iy * field.nx + ix]
        };
        let v_top_a = sample_v(&field_a, 22.5, 17.0);
        let v_bot_a = sample_v(&field_a, 22.5, 3.0);
        let v_top_b = sample_v(&field_b, 22.5, 17.0);
        let v_bot_b = sample_v(&field_b, 22.5, 3.0);
        assert!(
            v_top_a > v_bot_a * 4.0,
            "900 mA top branch ({v_top_a:.6} V) must drop far more than 100 mA bottom ({v_bot_a:.6} V)"
        );
        assert!(
            v_bot_b > v_top_b * 4.0,
            "swapped 900 mA bottom branch ({v_bot_b:.6} V) must drop far more than 100 mA top ({v_top_b:.6} V)"
        );
        assert!((v_top_a - v_bot_b).abs() / v_top_a.max(1e-9) < 0.05);

        // (b) Disconnected island: surviving island draws ONLY its own 0.4 A, not 1.0 A.
        let island_1 = vec![[0.0, 0.0], [16.0, 0.0], [16.0, 8.0], [0.0, 8.0]];
        let island_2 = vec![[22.0, 0.0], [34.0, 0.0], [34.0, 8.0], [22.0, 8.0]];
        let solo_res = solve_dc_drop(&DcDropRequest {
            regions: vec![vec![island_1.clone()], vec![island_2.clone()]],
            foil_thickness_mm: 0.035,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            sources: vec![DcContact::new([1.5, 4.0], 0.6)],
            sinks: vec![DcContact::load("U_MAIN", [14.5, 4.0], 0.6, Some(0.4))],
            current_a: 0.0,
            via_barrels: None,
            max_grid_axis: 96,
        })
        .ok_or_else(|| crate::Error::Invalid("solo island solve failed".into()))?;
        let dual_res = solve_dc_drop(&DcDropRequest {
            regions: vec![vec![island_1.clone()], vec![island_2]],
            foil_thickness_mm: 0.035,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            sources: vec![DcContact::new([1.5, 4.0], 0.6)],
            sinks: vec![
                DcContact::load("U_MAIN", [14.5, 4.0], 0.6, Some(0.4)),
                DcContact::load("U_ISOLATED", [30.0, 4.0], 0.6, Some(0.6)),
            ],
            current_a: 0.0,
            via_barrels: None,
            max_grid_axis: 96,
        })
        .ok_or_else(|| crate::Error::Invalid("dual island solve failed".into()))?;
        assert!((dual_res.applied_current_a - 0.4).abs() < 1e-9);
        assert!(
            (dual_res.delta_v_v - solo_res.delta_v_v).abs() < 1e-12,
            "disconnected island current must NEVER be dumped onto surviving island"
        );
        assert_eq!(dual_res.unresolved_loads.len(), 1);
        assert_eq!(
            dual_res.unresolved_loads[0].label.as_deref(),
            Some("U_ISOLATED")
        );
        assert_eq!(
            dual_res.unresolved_loads[0].reason,
            UnresolvedLoadReason::DisconnectedFromSource
        );

        // (c) Far off-copper contact reported as OffCopper (bounded snap <= r + grid_pitch),
        // and (d) None load current reported explicitly as UnknownCurrent.
        let mixed_res = solve_dc_drop(&DcDropRequest {
            regions: vec![vec![island_1]],
            foil_thickness_mm: 0.035,
            resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
            sources: vec![DcContact::new([1.5, 4.0], 0.6)],
            sinks: vec![
                DcContact::load("U_OK", [14.5, 4.0], 0.6, Some(0.5)),
                DcContact::load("U_OFF_COPPER", [10.0, 18.0], 0.5, Some(0.3)),
                DcContact::load("U_UNKNOWN_I", [12.0, 4.0], 0.6, None),
            ],
            current_a: 0.0,
            via_barrels: None,
            max_grid_axis: 64,
        })
        .ok_or_else(|| crate::Error::Invalid("mixed unresolved solve failed".into()))?;
        assert!((mixed_res.applied_current_a - 0.5).abs() < 1e-9);
        assert_eq!(mixed_res.unresolved_loads.len(), 2);
        assert_eq!(
            mixed_res.unresolved_loads[0].reason,
            UnresolvedLoadReason::OffCopper
        );
        assert_eq!(
            mixed_res.unresolved_loads[0].label.as_deref(),
            Some("U_OFF_COPPER")
        );
        assert_eq!(
            mixed_res.unresolved_loads[1].reason,
            UnresolvedLoadReason::UnknownCurrent
        );
        assert_eq!(
            mixed_res.unresolved_loads[1].label.as_deref(),
            Some("U_UNKNOWN_I")
        );
        Ok(())
    }
}
