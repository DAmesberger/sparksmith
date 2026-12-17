//! Non-blocking 3D PDN / IR-Drop GPU heatmap controller and legend overlay.
//!
//! Solves planar copper voltage drop and current density off the UI thread
//! using [`crate::gpu_compute::adapters::GpuPdnGridAdapter`] (with automatic
//! deterministic CPU PCG fallback when headless, GPU-less, or GPU SOR does not
//! meet residual tolerance), converts the solved [`DcDropField`] into a
//! zero-rebuild [`PdnHeatmapOverlay`], and publishes it to
//! [`crate::viewport::Viewport::set_pdn_heatmap`].
//!
//! Cancellation, convergence & 2D↔3D re-entry invariants:
//! - Changing mode, copper model, power rail, or document revision bumps the
//!   monotonic generation counter and flips the prior worker's `AtomicBool`
//!   cancel flag so stale results are never applied.
//! - Turning the heatmap Off cancels any in-flight solve and clears both the
//!   viewport overlay and cached overlay/legend.
//! - Leaving PCB 3D view while keeping the heatmap enabled clears the viewport
//!   overlay but retains `applied_overlay` alongside `applied_key`, immediately
//!   republishing it on 2D → 3D re-entry without recomputation.
//! - Unconverged solves never display a misleading mV/current-density heatmap;
//!   they clear the overlay and surface an explicit non-convergence status.
use crate::gpu_compute::GpuComputeContext;
use crate::gpu_compute::adapters::{GpuPdnGridAdapter, dc_drop_field_to_heatmap_overlay};
use crate::pcb_renderer::{PdnHeatmapMode, PdnHeatmapOverlay};
use egui::{
    Align2, Color32, CornerRadius, FontId, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};
use sparksmith_core::ids::Id;
use sparksmith_core::layout::dc_drop::DEFAULT_FOIL_THICKNESS_MM;
pub use sparksmith_core::layout::dc_drop::{
    CopperModel, PdnGridBackend, build_rail_pdn_model, discover_power_rails, pick_rail_layer,
    solve_dc_drop_field_with_backend,
};
use sparksmith_core::model::{CopperLayer, Project};
use sparksmith_ui::theme::{self, Tokens};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// Default grid resolution along the longer bounding-box axis for interactive 3D overlays.
const INTERACTIVE_GRID_AXIS: usize = 96;
/// Default blend opacity of the 3D heatmap overlay over board copper.
const OVERLAY_OPACITY: f32 = 0.82;

/// User-facing 3D PDN heatmap display mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PdnOverlayMode {
    #[default]
    Off,
    VoltageDrop,
    CurrentDensity,
}

impl PdnOverlayMode {
    /// Human-readable label for dropdowns and popovers.
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::VoltageDrop => "Voltage drop (IR)",
            Self::CurrentDensity => "Current density",
        }
    }

    /// Compact label for the PCB 3D Ribbon button.
    pub fn ribbon_label(self) -> &'static str {
        match self {
            Self::Off => "PDN Heatmap",
            Self::VoltageDrop => "PDN: IR drop",
            Self::CurrentDensity => "PDN: Current",
        }
    }

    /// Cycle `Off -> VoltageDrop -> CurrentDensity -> Off`.
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::VoltageDrop,
            Self::VoltageDrop => Self::CurrentDensity,
            Self::CurrentDensity => Self::Off,
        }
    }

    /// Corresponding renderer mode when active (`None` when `Off`).
    pub fn renderer_mode(self) -> Option<PdnHeatmapMode> {
        match self {
            Self::Off => None,
            Self::VoltageDrop => Some(PdnHeatmapMode::VoltageDrop),
            Self::CurrentDensity => Some(PdnHeatmapMode::CurrentDensity),
        }
    }
}

/// Physical scale and assumption metadata displayed in the 3D viewport corner
/// legend pill.
#[derive(Clone, Debug, PartialEq)]
pub struct PdnLegend {
    pub rail_name: String,
    pub mode: PdnOverlayMode,
    pub copper_model: CopperModel,
    pub min_val: f32,
    pub max_val: f32,
    pub unit: &'static str,
    pub current_a: f64,
    pub is_reference_current: bool,
    pub inferred_contacts: bool,
    pub synthetic_contacts: bool,
    pub unresolved_load_count: usize,
    pub layer_name: String,
    /// The layer is inner copper: the heatmap is drawn on that foil only,
    /// under the laminate above it, so the layers over it must be peeled.
    pub buried: bool,
}

impl PdnLegend {
    /// Formatted scale string (`min → max mV` or `min → max A/mm²`).
    pub fn range_text(&self) -> String {
        if self.unit == "mV" {
            if self.max_val < 1.0 {
                format!("{:.2} → {:.2} mV", self.min_val, self.max_val)
            } else {
                format!("{:.1} → {:.1} mV", self.min_val, self.max_val)
            }
        } else {
            format!("{:.2} → {:.2} {}", self.min_val, self.max_val, self.unit)
        }
    }

    /// Compact disclosure badges for any modeled assumptions or unresolved loads.
    pub fn badges_text(&self) -> String {
        let mut tags: Vec<String> = Vec::new();
        match self.copper_model {
            CopperModel::ActualCopper => tags.push("Actual copper".to_owned()),
            CopperModel::HypotheticalPlane => tags.push("Hypothetical plane".to_owned()),
        }
        if self.synthetic_contacts {
            tags.push("synthetic contacts".to_owned());
        } else if self.inferred_contacts {
            tags.push("assumed contacts".to_owned());
        }
        if self.unresolved_load_count > 0 {
            let plural = if self.unresolved_load_count == 1 {
                "load"
            } else {
                "loads"
            };
            tags.push(format!(
                "{} unresolved {plural}",
                self.unresolved_load_count
            ));
        }
        tags.join(" · ")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SolveKey {
    opening: u64,
    revision: u64,
    mode: PdnOverlayMode,
    copper_model: CopperModel,
    rail_net: Id,
}

struct ActiveSolve {
    key: SolveKey,
    cancel: Arc<AtomicBool>,
    rx: Receiver<SolveOutcome>,
}

struct SolveOutcome {
    generation: u64,
    key: SolveKey,
    result: Result<(PdnHeatmapOverlay, PdnLegend), String>,
}

/// Background 3D PDN heatmap solver state owned by [`crate::app::App`].
pub struct PdnHeatmapState {
    mode: PdnOverlayMode,
    copper_model: CopperModel,
    show_all_nets: bool,
    selected_rail: Option<Id>,
    generation: u64,
    in_flight: Option<ActiveSolve>,
    applied_key: Option<SolveKey>,
    applied_overlay: Option<PdnHeatmapOverlay>,
    legend: Option<PdnLegend>,
    last_error: Option<String>,
    viewport_has_overlay: bool,
    /// Lazily probed headless GPU compute context shared across solves (skipped in tests).
    gpu_ctx: Option<Arc<GpuComputeContext>>,
    gpu_probed: bool,
}

impl Default for PdnHeatmapState {
    fn default() -> Self {
        Self {
            mode: PdnOverlayMode::Off,
            copper_model: CopperModel::ActualCopper,
            show_all_nets: false,
            selected_rail: None,
            generation: 0,
            in_flight: None,
            applied_key: None,
            applied_overlay: None,
            legend: None,
            last_error: None,
            viewport_has_overlay: false,
            gpu_ctx: None,
            gpu_probed: false,
        }
    }
}

impl PdnHeatmapState {
    pub fn mode(&self) -> PdnOverlayMode {
        self.mode
    }

    pub fn copper_model(&self) -> CopperModel {
        self.copper_model
    }

    pub fn show_all_nets(&self) -> bool {
        self.show_all_nets
    }

    pub fn set_show_all_nets(&mut self, show_all: bool) {
        self.show_all_nets = show_all;
    }

    pub fn is_active(&self) -> bool {
        self.mode != PdnOverlayMode::Off
    }

    pub fn is_solving(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn selected_rail(&self) -> Option<Id> {
        self.selected_rail
    }

    pub fn legend(&self) -> Option<&PdnLegend> {
        self.legend.as_ref()
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Change the active display mode, cancelling any stale solve immediately.
    pub fn set_mode(&mut self, mode: PdnOverlayMode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.invalidate_solve();
    }

    /// Switch between [`CopperModel::ActualCopper`] and opt-in
    /// [`CopperModel::HypotheticalPlane`] planning mode.
    pub fn set_copper_model(&mut self, copper_model: CopperModel) {
        if self.copper_model == copper_model {
            return;
        }
        self.copper_model = copper_model;
        self.invalidate_solve();
    }

    /// Cycle `Off -> VoltageDrop -> CurrentDensity -> Off`.
    pub fn cycle_mode(&mut self) -> PdnOverlayMode {
        let next = self.mode.next();
        self.set_mode(next);
        next
    }

    /// Select a power rail net ID, triggering a fresh solve if active.
    pub fn set_rail(&mut self, rail: Option<Id>) {
        if self.selected_rail == rail {
            return;
        }
        self.selected_rail = rail;
        self.invalidate_solve();
    }

    /// Cancel any in-flight solve immediately (called on Stop, Off, or leaving 3D).
    pub fn cancel_in_flight(&mut self) -> bool {
        if let Some(job) = self.in_flight.take() {
            job.cancel.store(true, Ordering::Relaxed);
            self.generation = self.generation.wrapping_add(1);
            true
        } else {
            false
        }
    }

    fn invalidate_solve(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(job) = self.in_flight.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.applied_key = None;
        self.applied_overlay = None;
        self.last_error = None;
        if self.mode == PdnOverlayMode::Off {
            self.legend = None;
        }
    }

    /// Synchronize the 3D viewport's PDN heatmap overlay on each frame without
    /// blocking the UI thread.
    ///
    /// - When `in_pcb_3d` is `false` or `mode == Off`, cancels any active job
    ///   and clears the viewport overlay (`viewport.set_pdn_heatmap(None)`).
    /// - When re-entering 3D (`in_pcb_3d == true`) with a cached matching
    ///   `applied_key` and `applied_overlay`, immediately republishes the
    ///   cached overlay to `viewport` without recomputation.
    /// - Otherwise ensures a valid rail is selected, launches an off-thread
    ///   solve if needed, and polls completion.
    pub fn sync_viewport(
        &mut self,
        ctx: &egui::Context,
        in_pcb_3d: bool,
        opening: u64,
        revision: u64,
        project: &Project,
        viewport: &mut crate::viewport::Viewport,
    ) {
        if !in_pcb_3d || self.mode == PdnOverlayMode::Off {
            if let Some(job) = self.in_flight.take() {
                job.cancel.store(true, Ordering::Relaxed);
                self.generation = self.generation.wrapping_add(1);
            }
            if self.viewport_has_overlay || viewport.pdn_heatmap_active() {
                viewport.set_pdn_heatmap(None);
                self.viewport_has_overlay = false;
            }
            if self.mode == PdnOverlayMode::Off {
                self.applied_key = None;
                self.applied_overlay = None;
                self.legend = None;
                self.last_error = None;
            }
            return;
        }

        // Poll any running worker first (non-blocking).
        self.poll_worker(opening, revision, viewport);

        // Pick a valid rail (preferring the user's choice if it still exists).
        let (rails, _) = filtered_power_rails(project, self.show_all_nets);
        let rail_net = match self.selected_rail {
            Some(id) if rails.iter().any(|(r, _)| *r == id) => id,
            _ => {
                let first = rails.first().map(|(id, _)| *id);
                self.selected_rail = first;
                match first {
                    Some(id) => id,
                    None => {
                        self.last_error = Some("No nets available for PDN heatmap".into());
                        self.applied_overlay = None;
                        self.legend = None;
                        if self.viewport_has_overlay || viewport.pdn_heatmap_active() {
                            viewport.set_pdn_heatmap(None);
                            self.viewport_has_overlay = false;
                        }
                        return;
                    }
                }
            }
        };

        let wanted = SolveKey {
            opening,
            revision,
            mode: self.mode,
            copper_model: self.copper_model,
            rail_net,
        };
        if self.applied_key == Some(wanted) {
            if (!self.viewport_has_overlay || !viewport.pdn_heatmap_active())
                && let Some(ref overlay) = self.applied_overlay
            {
                viewport.set_pdn_heatmap(Some(overlay.clone()));
                self.viewport_has_overlay = true;
            }
            return;
        }
        if self.in_flight.as_ref().is_some_and(|j| j.key == wanted) {
            return;
        }

        // Launch off-thread solve for `wanted`, drawn on its copper layer only.
        let rail_plan = project.floorplan.power.iter().find(|r| r.net == rail_net);
        let layer = pick_rail_layer(project, rail_net, rail_plan, self.copper_model);
        let band = copper_z_band(project, layer);
        self.spawn_solve(ctx, wanted, project, band);
    }

    fn poll_worker(
        &mut self,
        opening: u64,
        revision: u64,
        viewport: &mut crate::viewport::Viewport,
    ) {
        let received = match self.in_flight.as_ref().map(|j| j.rx.try_recv()) {
            Some(Ok(outcome)) => Some(outcome),
            Some(Err(TryRecvError::Empty)) | None => return,
            Some(Err(TryRecvError::Disconnected)) => {
                self.in_flight = None;
                self.last_error = Some("PDN heatmap worker exited unexpectedly".into());
                return;
            }
        };
        self.in_flight = None;
        let Some(outcome) = received else {
            return;
        };
        if outcome.generation != self.generation
            || outcome.key.opening != opening
            || outcome.key.revision != revision
            || outcome.key.mode != self.mode
            || outcome.key.copper_model != self.copper_model
        {
            return;
        }
        match outcome.result {
            Ok((overlay, legend)) => {
                viewport.set_pdn_heatmap(Some(overlay.clone()));
                self.viewport_has_overlay = true;
                self.applied_key = Some(outcome.key);
                self.applied_overlay = Some(overlay);
                self.legend = Some(legend);
                self.last_error = None;
            }
            Err(err) => {
                viewport.set_pdn_heatmap(None);
                self.viewport_has_overlay = false;
                self.applied_key = Some(outcome.key);
                self.applied_overlay = None;
                self.legend = None;
                self.last_error = Some(err);
            }
        }
    }

    fn spawn_solve(
        &mut self,
        ctx: &egui::Context,
        key: SolveKey,
        project: &Project,
        band: (f32, f32),
    ) {
        if let Some(prev) = self.in_flight.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let project_owned = project.clone();
        let wake = ctx.clone();

        let (z_min, z_max) = band;

        if !self.gpu_probed {
            self.gpu_probed = true;
            if !cfg!(test) {
                self.gpu_ctx = GpuComputeContext::try_headless().map(Arc::new);
            }
        }
        let gpu_ctx = self.gpu_ctx.clone();

        let spawned = std::thread::Builder::new()
            .name("sparksmith-pdn-heatmap".into())
            .spawn(move || {
                let result = if cancel_worker.load(Ordering::Relaxed) {
                    Err("Cancelled".into())
                } else {
                    let backend = GpuPdnGridAdapter::new(gpu_ctx);
                    solve_rail_overlay_with_backend(
                        &project_owned,
                        key.rail_net,
                        key.mode,
                        key.copper_model,
                        z_min,
                        z_max,
                        &backend,
                    )
                };
                if !cancel_worker.load(Ordering::Relaxed) {
                    let _ = tx.send(SolveOutcome {
                        generation,
                        key,
                        result,
                    });
                    wake.request_repaint();
                }
            });

        match spawned {
            Ok(_) => {
                self.in_flight = Some(ActiveSolve { key, cancel, rx });
            }
            Err(err) => {
                self.last_error = Some(format!("could not start PDN solver thread: {err}"));
            }
        }
    }
}

/// Whether `(net_id, net_name)` is a power or ground rail suitable for the
/// default 3D PDN `Power rail` selector (declared in floorplan power rails or
/// classified as Ground/Power by net-name taxonomy).
pub fn is_power_or_ground_net(project: &Project, net_id: Id, net_name: &str) -> bool {
    if project.floorplan.power.iter().any(|r| r.net == net_id) {
        return true;
    }
    !matches!(
        sparksmith_assembly::classify_net_name(net_name),
        sparksmith_assembly::NetDomain::Signal
    )
}

/// Filter `discover_power_rails(project)` to power/ground rails by default so
/// boards with 60+ signal nets do not flood the 3D PDN rail picker. Returns
/// `(visible_rails, hidden_signal_count)`. Falls back to all discovered nets
/// when the board has zero recognizable power/ground rails.
pub fn filtered_power_rails(project: &Project, show_all_nets: bool) -> (Vec<(Id, String)>, usize) {
    let all = discover_power_rails(project);
    if show_all_nets {
        return (all, 0);
    }
    let power_only: Vec<(Id, String)> = all
        .iter()
        .filter(|(id, name)| is_power_or_ground_net(project, *id, name))
        .cloned()
        .collect();
    if power_only.is_empty() {
        (all, 0)
    } else {
        let hidden = all.len().saturating_sub(power_only.len());
        (power_only, hidden)
    }
}

/// Pure off-thread PDN solve for one rail on `project` using `backend`.
fn solve_rail_overlay_with_backend(
    project: &Project,
    rail_net: Id,
    mode: PdnOverlayMode,
    copper_model: CopperModel,
    z_min: f32,
    z_max: f32,
    backend: &dyn PdnGridBackend,
) -> Result<(PdnHeatmapOverlay, PdnLegend), String> {
    let renderer_mode = mode
        .renderer_mode()
        .ok_or_else(|| "PDN heatmap is off".to_owned())?;

    let model = build_rail_pdn_model(project, rail_net, copper_model, None, INTERACTIVE_GRID_AXIS)
        .map_err(|e| e.to_string())?;

    let (res, field) =
        solve_dc_drop_field_with_backend(&model.request, backend).ok_or_else(|| {
            format!(
                "PDN solver could not connect source and load copper for {} on {}",
                model.rail_name,
                model.layer.name()
            )
        })?;

    if !res.converged {
        return Err(format!(
            "PDN solver did not converge for {} on {} after {} iterations (residual {:.2e})",
            model.rail_name,
            model.layer.name(),
            res.iterations,
            res.relative_residual
        ));
    }

    if res.applied_current_a <= 0.0 {
        return Err(format!(
            "No resolved load current on {} ({} unresolved load(s))",
            model.rail_name,
            res.unresolved_loads.len()
        ));
    }

    let overlay =
        dc_drop_field_to_heatmap_overlay(&field, renderer_mode, z_min, z_max, OVERLAY_OPACITY);

    let (min_val, max_val, unit) = match mode {
        PdnOverlayMode::VoltageDrop => {
            let max_mv = ((field.v_max - field.v_min).max(0.0)) * 1_000.0;
            (0.0_f32, max_mv, "mV")
        }
        PdnOverlayMode::CurrentDensity => (0.0_f32, field.j_max.max(0.0), "A/mm²"),
        PdnOverlayMode::Off => (0.0_f32, 0.0_f32, "mV"),
    };

    let legend = PdnLegend {
        rail_name: model.rail_name,
        mode,
        copper_model: model.assumptions.copper_model,
        min_val,
        max_val,
        unit,
        current_a: res.applied_current_a,
        is_reference_current: model.assumptions.is_reference_current,
        inferred_contacts: model.assumptions.inferred_contacts,
        synthetic_contacts: model.assumptions.synthetic_contacts,
        unresolved_load_count: res.unresolved_loads.len(),
        layer_name: model.layer.name(),
        buried: !matches!(model.layer, CopperLayer::Top | CopperLayer::Bottom),
    };
    Ok((overlay, legend))
}

/// How far past an outer foil's free face the heatmap still draws: the
/// solder mask conforming over the copper and the finish plated on its
/// pads, which is what a person sees of outer copper. Thicker than any
/// mask the stackup allows, far thinner than a component standing there.
const OUTER_COVER_MM: f64 = 0.06;
/// Slack either side of a foil, for the mesh's float rounding.
const BAND_SLACK_MM: f64 = 0.002;

/// The world z band the heatmap of `layer` colours: that foil (in the 3D
/// scene's frame, z = 0 at the laminate's bottom face, as
/// [`sparksmith_core::Stackup::copper_span`] gives it) and, on an outer
/// layer, the mask and finish over it. Beta.2 QA BUG-S4-08: the band was
/// the whole model's height, so the colours draped over the component
/// bodies too.
pub(crate) fn copper_z_band(project: &Project, layer: CopperLayer) -> (f32, f32) {
    let (low, high) = project
        .stackup
        .copper_span(layer)
        .filter(|(a, b)| a.is_finite() && b.is_finite())
        .unwrap_or((0.0, DEFAULT_FOIL_THICKNESS_MM));
    let (low, high) = match layer {
        CopperLayer::Top => (low, high + OUTER_COVER_MM),
        CopperLayer::Bottom => (low - OUTER_COVER_MM, high),
        _ => (low, high),
    };
    ((low - BAND_SLACK_MM) as f32, (high + BAND_SLACK_MM) as f32)
}

/// Paint the compact 3D PDN heatmap legend pill in the bottom-right corner of
/// the 3D viewport `canvas_rect`. Returns `true` if the user clicked its close
/// (`×`) button to turn the heatmap Off.
pub fn show_legend_pill(ui: &mut Ui, canvas_rect: Rect, state: &PdnHeatmapState) -> bool {
    if !state.is_active() {
        return false;
    }
    let t = Tokens::get();
    let dark = theme::is_dark();
    let bg = if dark {
        Color32::from_rgba_unmultiplied(24, 27, 34, 232)
    } else {
        Color32::from_rgba_unmultiplied(248, 249, 252, 238)
    };
    let border = if dark {
        Color32::from_rgba_unmultiplied(82, 92, 110, 170)
    } else {
        Color32::from_rgba_unmultiplied(178, 186, 200, 190)
    };
    let fg = if dark {
        Color32::from_rgb(236, 240, 246)
    } else {
        Color32::from_rgb(28, 32, 40)
    };
    let dim = t.text_dim;

    let (title_text, detail_text, show_ramp) = if state.is_solving() {
        (
            format!("PDN · {}", state.mode.label()),
            "Solving off-thread…".to_owned(),
            false,
        )
    } else if let Some(legend) = state.legend() {
        let cur = if legend.is_reference_current {
            format!("{:.1} A ref", legend.current_a)
        } else {
            format!("{:.2} A", legend.current_a)
        };
        let badges = legend.badges_text();
        let mut parts = vec![legend.range_text(), cur];
        if !badges.is_empty() {
            parts.push(badges);
        }
        if legend.buried {
            parts.push("peel the layers over it to see it".to_owned());
        }
        (
            format!(
                "{} · {} ({})",
                legend.rail_name,
                legend.mode.label(),
                legend.layer_name
            ),
            parts.join("  ·  "),
            true,
        )
    } else if let Some(err) = state.last_error() {
        (
            format!("PDN · {}", state.mode.label()),
            err.to_owned(),
            false,
        )
    } else {
        return false;
    };

    let title_galley =
        ui.painter()
            .layout_no_wrap(title_text, FontId::proportional(t.font_small), fg);
    let detail_galley =
        ui.painter()
            .layout_no_wrap(detail_text, FontId::proportional(t.font_caption), dim);

    let pad = vec2(10.0, 7.0);
    let close_size = 18.0;
    let ramp_h = if show_ramp { 8.0 } else { 0.0 };
    let ramp_gap = if show_ramp { 5.0 } else { 0.0 };
    let content_w = title_galley
        .size()
        .x
        .max(detail_galley.size().x)
        .max(150.0)
        .min((canvas_rect.width() - 48.0).max(120.0));
    let pill_w = content_w + pad.x * 2.0 + close_size + 6.0;
    let pill_h =
        pad.y * 2.0 + title_galley.size().y + 3.0 + detail_galley.size().y + ramp_gap + ramp_h;

    let margin_x = t.space_12;
    let margin_bottom = crate::kit::navigation_band() + t.space_8;
    let pill_min = pos2(
        (canvas_rect.right() - margin_x - pill_w).max(canvas_rect.left() + margin_x),
        (canvas_rect.bottom() - margin_bottom - pill_h).max(canvas_rect.top() + t.space_8),
    );
    let pill_rect = Rect::from_min_size(pill_min, vec2(pill_w, pill_h));

    let painter = ui.painter().with_clip_rect(canvas_rect);
    painter.rect_filled(pill_rect, CornerRadius::same(8), bg);
    painter.rect_stroke(
        pill_rect,
        CornerRadius::same(8),
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );

    let text_x = pill_rect.left() + pad.x;
    let mut y = pill_rect.top() + pad.y;
    painter.galley(pos2(text_x, y), title_galley.clone(), fg);
    y += title_galley.size().y + 3.0;

    if show_ramp {
        let ramp_rect = Rect::from_min_size(pos2(text_x, y), vec2(content_w, ramp_h));
        paint_ramp_bar(&painter, ramp_rect, state.mode);
        y += ramp_h + ramp_gap;
    }
    painter.galley(pos2(text_x, y), detail_galley, dim);

    // Interactive close (`×`) button at top-right of the legend pill.
    let close_rect = Rect::from_min_size(
        pos2(
            pill_rect.right() - pad.x - close_size,
            pill_rect.top() + pad.y - 1.0,
        ),
        vec2(close_size, close_size),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("pdn-legend-close")
            .max_rect(close_rect),
    );
    let (_, close_resp) = child.allocate_exact_size(vec2(close_size, close_size), Sense::click());
    if close_resp.hovered() {
        painter.rect_filled(close_rect, CornerRadius::same(4), t.hover);
    }
    painter.text(
        close_rect.center(),
        Align2::CENTER_CENTER,
        "×",
        FontId::proportional(13.0),
        fg,
    );
    close_resp
        .on_hover_text("Turn off 3D PDN heatmap")
        .clicked()
}

fn paint_ramp_bar(painter: &egui::Painter, rect: Rect, mode: PdnOverlayMode) {
    const STEPS: usize = 24;
    let stops: [[u8; 3]; 5] = match mode {
        PdnOverlayMode::CurrentDensity => [
            [14, 10, 36],
            [110, 24, 109],
            [197, 61, 77],
            [247, 146, 15],
            [252, 254, 164],
        ],
        _ => [
            [12, 10, 34],
            [92, 26, 122],
            [179, 54, 122],
            [244, 118, 92],
            [252, 252, 191],
        ],
    };
    let step_w = rect.width() / (STEPS as f32);
    for i in 0..STEPS {
        let u = (i as f32) / ((STEPS - 1) as f32);
        let scaled = u * ((stops.len() - 1) as f32);
        let idx = (scaled.floor() as usize).min(stops.len() - 2);
        let frac = scaled - (idx as f32);
        let a = stops[idx];
        let b = stops[idx + 1];
        let lerp = |x: u8, y: u8| -> u8 {
            (f32::from(x) + (f32::from(y) - f32::from(x)) * frac)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        let color = Color32::from_rgb(lerp(a[0], b[0]), lerp(a[1], b[1]), lerp(a[2], b[2]));
        let seg = Rect::from_min_max(
            pos2(rect.left() + (i as f32) * step_w, rect.top()),
            pos2(rect.left() + ((i + 1) as f32) * step_w + 0.5, rect.bottom()),
        );
        painter.rect_filled(seg, CornerRadius::ZERO, color);
    }
    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(0.75, Color32::from_rgba_unmultiplied(255, 255, 255, 48)),
        StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Pos2;
    use sparksmith_core::Engine;
    use sparksmith_core::layout::dc_drop::{DcGridSystem, PdnGridSolution};
    use sparksmith_core::model::Track;
    use sparksmith_core::units::{Nm, PointNm};
    use std::time::{Duration, Instant};

    /// Build a demo project with a real routed copper trace joining the two
    /// demo net pads so [`CopperModel::ActualCopper`] has physical copper.
    fn routed_demo_project() -> Result<(Project, Id), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        let net_id = project
            .nets
            .iter()
            .find(|n| n.terminals.len() >= 2)
            .ok_or("demo has no 2-pad net")?
            .id;
        let pads: Vec<_> = sparksmith_core::layout::pads(&project)
            .into_iter()
            .filter(|p| p.net == net_id)
            .collect();
        if pads.len() < 2 {
            return Err("demo net needs two pads".into());
        }
        let p0 = pads[0].position;
        let p1 = pads[1].position;
        project.tracks.push(Track {
            id: 9001,
            net: net_id,
            start: PointNm::from_mm_f64_rounded(p0)?,
            end: PointNm::from_mm_f64_rounded(p1)?,
            width_nm: Nm::from_mm_f64_rounded(0.8)?,
            layer: CopperLayer::Top,
            arc: None,
            teardrop: None,
            locked: false,
        });
        Ok((project, net_id))
    }

    #[test]
    fn toggle_solves_off_thread_republishes_on_3d_reentry_and_clears_on_off()
    -> Result<(), Box<dyn std::error::Error>> {
        let (project, _rail_net) = routed_demo_project()?;
        let opening = 1u64;
        let revision = 1u64;
        let mut viewport = crate::viewport::Viewport::detached();
        let ctx = egui::Context::default();
        let mut pdn = PdnHeatmapState::default();

        assert!(!pdn.is_active());
        assert!(!viewport.pdn_heatmap_active());

        // Turn on VoltageDrop mode in 3D view -> spawns background solve immediately without blocking.
        pdn.set_mode(PdnOverlayMode::VoltageDrop);
        let t0 = Instant::now();
        pdn.sync_viewport(&ctx, true, opening, revision, &project, &mut viewport);
        let sync_elapsed = t0.elapsed();
        assert!(
            sync_elapsed < Duration::from_millis(50),
            "sync_viewport must launch off-thread without blocking UI (took {sync_elapsed:?})"
        );
        assert!(pdn.is_solving() || viewport.pdn_heatmap_active());

        // Poll until the background thread finishes and publishes to viewport.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !viewport.pdn_heatmap_active() {
            assert!(
                Instant::now() < deadline,
                "PDN background solve timed out (err={:?})",
                pdn.last_error()
            );
            std::thread::sleep(Duration::from_millis(5));
            pdn.sync_viewport(&ctx, true, opening, revision, &project, &mut viewport);
        }

        let legend = pdn.legend().ok_or("expected legend after solve")?;
        assert_eq!(legend.mode, PdnOverlayMode::VoltageDrop);
        assert_eq!(legend.copper_model, CopperModel::ActualCopper);
        assert_eq!(legend.unit, "mV");
        assert!(legend.range_text().contains("mV"));

        // Verify legend pill paints cleanly in 3D viewport corner.
        let canvas = Rect::from_min_size(Pos2::ZERO, vec2(900.0, 600.0));
        let mut closed = true;
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            closed = show_legend_pill(ui, canvas, &pdn);
        });
        assert!(!closed);

        // C4 regression: leaving 3D view with mode still VoltageDrop clears the viewport overlay.
        pdn.sync_viewport(&ctx, false, opening, revision, &project, &mut viewport);
        assert!(
            !viewport.pdn_heatmap_active(),
            "leaving 3D view must clear viewport PDN heatmap"
        );

        // Re-entering 3D at the SAME (opening, revision) with mode still VoltageDrop
        // immediately republishes the cached overlay AND keeps the matching legend!
        pdn.sync_viewport(&ctx, true, opening, revision, &project, &mut viewport);
        assert!(
            viewport.pdn_heatmap_active(),
            "re-entering 3D must immediately restore the PDN heatmap overlay"
        );
        assert!(
            pdn.legend().is_some(),
            "re-entering 3D must retain the matching PDN legend"
        );
        assert!(
            !pdn.is_solving(),
            "re-entering 3D at the same revision must republish without recomputing"
        );

        // Switching Off keeps both cleared.
        pdn.set_mode(PdnOverlayMode::Off);
        pdn.sync_viewport(&ctx, true, opening, revision, &project, &mut viewport);
        assert!(!viewport.pdn_heatmap_active());
        assert!(pdn.legend().is_none());
        Ok(())
    }

    /// C1 regression: an unconverged solver backend must NEVER produce a
    /// displayed mV drop legend or heatmap overlay.
    #[test]
    fn c1_unconverged_backend_surfaces_error_instead_of_mv_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        struct UnconvergedBackend;
        impl PdnGridBackend for UnconvergedBackend {
            fn solve_grid(&self, system: &DcGridSystem) -> PdnGridSolution {
                PdnGridSolution {
                    voltage_v: vec![0.0; system.nx * system.ny],
                    iterations: 400,
                    converged: false,
                }
            }
        }

        let (project, rail_net) = routed_demo_project()?;
        let err = solve_rail_overlay_with_backend(
            &project,
            rail_net,
            PdnOverlayMode::VoltageDrop,
            CopperModel::ActualCopper,
            0.0,
            2.0,
            &UnconvergedBackend,
        )
        .err()
        .ok_or("unconverged backend must fail rather than emit an unconverged mV overlay")?;
        assert!(
            err.contains("did not converge"),
            "unexpected non-convergence error: {err}"
        );
        Ok(())
    }

    /// C2 regression: unrouted board refuses ActualCopper rather than silently
    /// modeling a full-board plane, while opt-in HypotheticalPlane succeeds and
    /// badges itself explicitly in `PdnLegend`.
    #[test]
    fn c2_unrouted_rail_refuses_actual_copper_and_badges_opt_in_hypothetical_plane()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let project = engine.project();
        let rail_net = project
            .nets
            .iter()
            .find(|n| n.terminals.len() >= 2)
            .ok_or("missing 2-pad net")?
            .id;
        let backend = GpuPdnGridAdapter::new(None);

        let actual_err = solve_rail_overlay_with_backend(
            project,
            rail_net,
            PdnOverlayMode::VoltageDrop,
            CopperModel::ActualCopper,
            0.0,
            2.0,
            &backend,
        )
        .err()
        .ok_or("unrouted rail must fail under ActualCopper")?;
        assert!(actual_err.contains("No routed tracks or computed pours"));

        let (_overlay, legend) = solve_rail_overlay_with_backend(
            project,
            rail_net,
            PdnOverlayMode::VoltageDrop,
            CopperModel::HypotheticalPlane,
            0.0,
            2.0,
            &backend,
        )
        .map_err(|e| format!("opt-in HypotheticalPlane failed: {e}"))?;
        assert_eq!(legend.copper_model, CopperModel::HypotheticalPlane);
        assert!(legend.badges_text().contains("Hypothetical plane"));

        let mut pdn = PdnHeatmapState::default();
        assert_eq!(pdn.copper_model(), CopperModel::ActualCopper);
        pdn.set_copper_model(CopperModel::HypotheticalPlane);
        assert_eq!(pdn.copper_model(), CopperModel::HypotheticalPlane);
        Ok(())
    }

    /// Beta.2 QA BUG-S4-08: the heatmap's z band was the whole model's
    /// height, so its colours draped over the component bodies. The band of
    /// an outer layer now holds that layer's copper whole and leaves every
    /// component body standing above it outside, but for a sliver no
    /// thicker than the mask.
    #[test]
    fn the_heatmap_band_holds_its_copper_and_no_component_body()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_solidcraft::material::BodyKind;
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let project = crate::model_scene::tests::demo_project()?;
        let model = sparksmith_solidcraft::project::build(&project)?;
        for layer in [CopperLayer::Top, CopperLayer::Bottom] {
            let (low, high) = copper_z_band(&project, layer);
            let copper: Vec<_> = model
                .geometry
                .iter()
                .filter(|g| {
                    matches!(
                        g.kind,
                        BodyKind::CopperTrack | BodyKind::PadCopper | BodyKind::FillCopper
                    ) && g.layer == Some(layer)
                })
                .collect();
            if copper.is_empty() && layer == CopperLayer::Bottom {
                continue;
            }
            assert!(!copper.is_empty(), "no {layer:?} copper in the demo");
            for g in copper {
                assert!(
                    g.min[2] as f32 >= low && g.max[2] as f32 <= high,
                    "{layer:?} copper {:?}..{:?} outside {low}..{high}",
                    g.min[2],
                    g.max[2]
                );
            }
            let bodies: Vec<_> = model
                .geometry
                .iter()
                .filter(|g| {
                    matches!(
                        g.kind,
                        BodyKind::PackageBody
                            | BodyKind::ModelBody
                            | BodyKind::ChipResistor
                            | BodyKind::ChipCapacitor
                    )
                })
                .collect();
            assert!(!bodies.is_empty(), "no component bodies in the demo");
            for g in bodies {
                let inside = (g.max[2] as f32).min(high) - (g.min[2] as f32).max(low);
                let tall = (g.max[2] - g.min[2]) as f32;
                assert!(
                    inside < 0.07 && inside < tall * 0.5,
                    "{layer:?} band {low}..{high} covers {inside} mm of a {tall} mm body"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn current_density_mode_produces_a_per_mm2_legend() -> Result<(), Box<dyn std::error::Error>> {
        let (project, _rail_net) = routed_demo_project()?;
        let opening = 1u64;
        let revision = 1u64;
        let mut viewport = crate::viewport::Viewport::detached();
        let ctx = egui::Context::default();
        let mut pdn = PdnHeatmapState::default();

        pdn.set_mode(PdnOverlayMode::CurrentDensity);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !viewport.pdn_heatmap_active() {
            assert!(
                Instant::now() < deadline,
                "PDN CurrentDensity solve timed out (err={:?})",
                pdn.last_error()
            );
            pdn.sync_viewport(&ctx, true, opening, revision, &project, &mut viewport);
            std::thread::sleep(Duration::from_millis(5));
        }

        let legend = pdn.legend().ok_or("expected legend")?;
        assert_eq!(legend.mode, PdnOverlayMode::CurrentDensity);
        assert_eq!(legend.unit, "A/mm²");
        assert!(legend.max_val > 0.0);
        assert!(
            legend.badges_text().contains("Actual copper"),
            "active ActualCopper mode must display explicit badge: {}",
            legend.badges_text()
        );
        Ok(())
    }

    #[test]
    fn power_rail_filtering_hides_signal_nets_by_default_and_shows_all_when_toggled()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut project = Project::default();
        // Add 3 power/ground rails + 25 signal nets with tracks.
        let mut add_net = |id: u64, name: &str| {
            project.nets.push(sparksmith_core::model::Net {
                id,
                name: name.to_owned(),
                terminals: Vec::new(),
            });
            project.tracks.push(sparksmith_core::model::Track {
                id: 1000 + id,
                net: id,
                start: sparksmith_core::units::PointNm::ORIGIN,
                end: sparksmith_core::units::PointNm::from_mm_f64_rounded([5.0, 0.0])
                    .unwrap_or(sparksmith_core::units::PointNm::ORIGIN),
                width_nm: sparksmith_core::units::Nm::from_mm_f64_rounded(0.2)
                    .unwrap_or(sparksmith_core::units::Nm::ZERO),
                layer: CopperLayer::Top,
                arc: None,
                teardrop: None,
                locked: false,
            });
        };
        add_net(1, "GND");
        add_net(2, "3V3");
        add_net(3, "5V_VBUS");
        for i in 0..25u64 {
            add_net(10 + i, &format!("SPI_DATA_{i}"));
        }

        let (filtered, hidden) = filtered_power_rails(&project, false);
        assert_eq!(
            filtered.len(),
            3,
            "only power/ground rails shown by default"
        );
        assert_eq!(hidden, 25, "25 signal nets hidden by default");
        assert!(filtered.iter().all(|(_, n)| !n.starts_with("SPI_DATA_")));

        let (all, hidden_all) = filtered_power_rails(&project, true);
        assert_eq!(all.len(), 28, "Show all nets exposes all 28 nets");
        assert_eq!(hidden_all, 0);
        Ok(())
    }
}
