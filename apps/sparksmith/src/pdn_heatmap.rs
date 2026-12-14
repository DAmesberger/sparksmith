//! Non-blocking 3D PDN / IR-Drop GPU heatmap controller and legend overlay.
//!
//! Solves planar copper voltage drop and current density off the UI thread
//! using [`crate::gpu_compute::adapters::GpuPdnGridAdapter`] (with automatic
//! deterministic CPU fallback when headless or GPU-less), converts the solved
//! [`DcDropField`] into a zero-rebuild [`PdnHeatmapOverlay`], and publishes it
//! to [`crate::viewport::Viewport::set_pdn_heatmap`].
//!
//! Cancellation & generation-token invariant:
//! - Changing mode, power rail, or document revision immediately bumps the
//!   monotonic generation counter and flips the prior worker's `AtomicBool`
//!   cancel flag so stale results are never applied.
//! - Turning the heatmap Off or leaving PCB 3D view immediately cancels any
//!   in-flight solve and clears the viewport overlay (`set_pdn_heatmap(None)`).
use crate::gpu_compute::GpuComputeContext;
use crate::gpu_compute::adapters::{GpuPdnGridAdapter, dc_drop_field_to_heatmap_overlay};
use crate::pcb_renderer::{PdnHeatmapMode, PdnHeatmapOverlay};
use egui::{
    Align2, Color32, CornerRadius, FontId, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};
use sparksmith_core::geometry::Point;
use sparksmith_core::ids::Id;
use sparksmith_core::layout::dc_drop::{
    COPPER_RESISTIVITY_OHM_MM, DcContact, DcDropRequest, solve_dc_drop_field_with_backend,
};
use sparksmith_core::model::board::flatten;
use sparksmith_core::model::floorplan::PowerCarrier;
use sparksmith_core::model::{CopperLayer, Project};
use sparksmith_ui::theme::{self, Tokens};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// Flattening tolerance (mm) for board outlines when synthesizing a plane mask.
const OUTLINE_FLATTEN_MM: f64 = 0.25;
/// Default copper foil thickness (1 oz = 35 µm) when a stackup layer span is unavailable.
const DEFAULT_FOIL_MM: f64 = 0.035;
/// Nominal reference branch current (A) when the selected rail has no explicit
/// load current in the floorplan power tree; clearly flagged in the legend pill.
const NOMINAL_REF_CURRENT_A: f64 = 1.0;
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

/// Physical scale metadata displayed in the 3D viewport corner legend pill.
#[derive(Clone, Debug, PartialEq)]
pub struct PdnLegend {
    pub rail_name: String,
    pub mode: PdnOverlayMode,
    pub min_val: f32,
    pub max_val: f32,
    pub unit: &'static str,
    pub current_a: f64,
    pub is_reference_current: bool,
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SolveKey {
    opening: u64,
    revision: u64,
    mode: PdnOverlayMode,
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
    selected_rail: Option<Id>,
    generation: u64,
    in_flight: Option<ActiveSolve>,
    applied_key: Option<SolveKey>,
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
            selected_rail: None,
            generation: 0,
            in_flight: None,
            applied_key: None,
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
    /// - When `in_pcb_3d` is `true` and `mode != Off`, ensures a valid rail is
    ///   selected, launches an off-thread solve if needed, and polls completion.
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
                self.legend = None;
                self.last_error = None;
            }
            return;
        }

        // Poll any running worker first (non-blocking).
        self.poll_worker(opening, revision, viewport);

        // Pick a valid rail (preferring the user's choice if it still exists).
        let rails = discover_power_rails(project);
        let rail_net = match self.selected_rail {
            Some(id) if rails.iter().any(|(r, _)| *r == id) => id,
            _ => {
                let first = rails.first().map(|(id, _)| *id);
                self.selected_rail = first;
                match first {
                    Some(id) => id,
                    None => {
                        self.last_error = Some("No nets available for PDN heatmap".into());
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
            rail_net,
        };
        if self.applied_key == Some(wanted) {
            return;
        }
        if self.in_flight.as_ref().is_some_and(|j| j.key == wanted) {
            return;
        }

        // Launch off-thread solve for `wanted`, drawn on its copper layer only.
        let rail_plan = project.floorplan.power.iter().find(|r| r.net == rail_net);
        let layer = pick_rail_layer(project, rail_net, rail_plan);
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
        {
            return;
        }
        match outcome.result {
            Ok((overlay, legend)) => {
                viewport.set_pdn_heatmap(Some(overlay));
                self.viewport_has_overlay = true;
                self.applied_key = Some(outcome.key);
                self.legend = Some(legend);
                self.last_error = None;
            }
            Err(err) => {
                viewport.set_pdn_heatmap(None);
                self.viewport_has_overlay = false;
                self.applied_key = Some(outcome.key);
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
                    solve_rail_overlay(
                        &project_owned,
                        key.rail_net,
                        key.mode,
                        z_min,
                        z_max,
                        gpu_ctx,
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
    if u == "GND"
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
    {
        return true;
    }
    false
}

/// Pure off-thread PDN solve for one rail on `project`.
fn solve_rail_overlay(
    project: &Project,
    rail_net: Id,
    mode: PdnOverlayMode,
    z_min: f32,
    z_max: f32,
    gpu_ctx: Option<Arc<GpuComputeContext>>,
) -> Result<(PdnHeatmapOverlay, PdnLegend), String> {
    let renderer_mode = mode
        .renderer_mode()
        .ok_or_else(|| "PDN heatmap is off".to_owned())?;
    let rail_name = project
        .net(rail_net)
        .map(|n| n.name.clone())
        .ok_or_else(|| "Selected rail net no longer exists".to_owned())?;

    let rail_plan = project.floorplan.power.iter().find(|r| r.net == rail_net);

    // 1. Choose target copper layer (computed fill -> power plan plane -> most tracks -> Top).
    let target_layer = pick_rail_layer(project, rail_net, rail_plan);

    // 2. Gather conducting copper regions: computed fills on target layer first,
    //    falling back to the flattened board outline plane so every board renders.
    let mut regions: Vec<Vec<Vec<Point>>> = Vec::new();
    for fill in &project.fills {
        if fill.layer == target_layer
            && fill.net == Some(rail_net)
            && let Some(computed) = &fill.computed
        {
            for r in &computed.regions {
                let mut rings = Vec::with_capacity(1 + r.holes.len());
                rings.push(r.outer.iter().map(|p| p.to_mm_f64()).collect());
                rings.extend(
                    r.holes
                        .iter()
                        .map(|h| h.iter().map(|p| p.to_mm_f64()).collect()),
                );
                regions.push(rings);
            }
        }
    }
    if regions.is_empty() {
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
    }
    if regions.is_empty() {
        return Err(format!("No board copper region found for {rail_name}"));
    }

    // 3. Copper foil thickness from stackup.
    let foil_mm = stackup_foil_thickness_mm(project, target_layer);

    // 4. Resolve source & sink contacts and total current.
    let (sources, sinks, current_a, is_reference_current) =
        resolve_contacts_and_current(project, rail_net, rail_plan, &regions);

    let req = DcDropRequest {
        regions,
        foil_thickness_mm: foil_mm,
        resistivity_ohm_mm: COPPER_RESISTIVITY_OHM_MM,
        sources,
        sinks,
        current_a,
        via_barrels: None,
        max_grid_axis: INTERACTIVE_GRID_AXIS,
    };

    let backend = GpuPdnGridAdapter::new(gpu_ctx);
    let (_res, field) = solve_dc_drop_field_with_backend(&req, &backend).ok_or_else(|| {
        format!("PDN solver could not build a connected copper grid for {rail_name}")
    })?;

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
        rail_name,
        mode,
        min_val,
        max_val,
        unit,
        current_a,
        is_reference_current,
        layer_name: target_layer.name(),
        buried: !matches!(target_layer, CopperLayer::Top | CopperLayer::Bottom),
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
        .unwrap_or((0.0, DEFAULT_FOIL_MM));
    let (low, high) = match layer {
        CopperLayer::Top => (low, high + OUTER_COVER_MM),
        CopperLayer::Bottom => (low - OUTER_COVER_MM, high),
        _ => (low, high),
    };
    ((low - BAND_SLACK_MM) as f32, (high + BAND_SLACK_MM) as f32)
}

fn stackup_foil_thickness_mm(project: &Project, layer: CopperLayer) -> f64 {
    const MIN_FOIL_THICKNESS_MM: f64 = 0.005;
    project
        .stackup
        .copper_span(layer)
        .map(|(a, b)| (b - a).abs())
        .filter(|t| t.is_finite() && *t >= MIN_FOIL_THICKNESS_MM)
        .unwrap_or(DEFAULT_FOIL_MM)
}

fn pick_rail_layer(
    project: &Project,
    rail_net: Id,
    rail_plan: Option<&sparksmith_core::model::floorplan::PowerRailPlan>,
) -> CopperLayer {
    if let Some(fill) = project
        .fills
        .iter()
        .find(|f| f.net == Some(rail_net) && f.computed.is_some())
    {
        return fill.layer;
    }
    if let Some(plan) = rail_plan {
        for branch in &plan.branches {
            if let PowerCarrier::Plane { layer } = branch.carrier {
                return layer;
            }
        }
    }
    if let Some(track) = project.tracks.iter().find(|t| t.net == rail_net) {
        return track.layer;
    }
    CopperLayer::Top
}

fn resolve_contacts_and_current(
    project: &Project,
    rail_net: Id,
    rail_plan: Option<&sparksmith_core::model::floorplan::PowerRailPlan>,
    regions: &[Vec<Vec<Point>>],
) -> (Vec<DcContact>, Vec<DcContact>, f64, bool) {
    let mut sources = Vec::new();
    let mut sinks = Vec::new();
    let mut explicit_current_ua: u64 = 0;

    if let Some(plan) = rail_plan {
        for load in &plan.loads {
            if let Some(ua) = load.current_ua {
                explicit_current_ua = explicit_current_ua.saturating_add(u64::from(ua));
            }
            if let Some(pos) = placement_pos(project, load.instance) {
                sinks.push(DcContact {
                    position: pos,
                    radius_mm: 0.8,
                    thermal_spokes: None,
                });
            }
        }
        if explicit_current_ua == 0 {
            for branch in &plan.branches {
                if let Some(ua) = branch.current_ua {
                    explicit_current_ua = explicit_current_ua.saturating_add(u64::from(ua));
                }
            }
        }
        if let Some(src_inst) = plan.source_instance
            && let Some(pos) = placement_pos(project, src_inst)
        {
            sources.push(DcContact {
                position: pos,
                radius_mm: 0.9,
                thermal_spokes: None,
            });
        }
    }

    // Fall back to actual world pads connected to `rail_net`.
    if sources.is_empty() || sinks.is_empty() {
        let mut net_pads: Vec<(Id, Point)> = sparksmith_core::layout::pads(project)
            .into_iter()
            .filter(|p| p.net == rail_net)
            .map(|p| (p.instance, p.position))
            .collect();
        // Sort deterministically by designator prefix (connectors J* / regulators U* first),
        // then coordinates, so source selection is stable across runs.
        net_pads.sort_by(|(ia, pa), (ib, pb)| {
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
            && let Some((_, src_pos)) = net_pads.first().copied()
        {
            sources.push(DcContact {
                position: src_pos,
                radius_mm: 0.8,
                thermal_spokes: None,
            });
        }
        if sinks.is_empty() {
            let src_pos = sources.first().map(|c| c.position);
            for &(_, pos) in net_pads.iter().skip(1) {
                let far_enough = src_pos.is_none_or(|s| {
                    let dx = pos[0] - s[0];
                    let dy = pos[1] - s[1];
                    (dx * dx + dy * dy).sqrt() > 0.5
                });
                if far_enough {
                    sinks.push(DcContact {
                        position: pos,
                        radius_mm: 0.7,
                        thermal_spokes: None,
                    });
                }
            }
        }
    }

    // Last resort: place opposing reference contacts inside the region bounding box
    // so a single-pad or unpopulated rail still produces a valid planar field.
    if sources.is_empty() || sinks.is_empty() {
        let (min_x, min_y, max_x, max_y) = regions_bounds(regions);
        let cy = 0.5 * (min_y + max_y);
        let dx = (max_x - min_x).max(1.0);
        if sources.is_empty() {
            sources.push(DcContact {
                position: [min_x + 0.15 * dx, cy],
                radius_mm: 0.9,
                thermal_spokes: None,
            });
        }
        if sinks.is_empty() {
            sinks.push(DcContact {
                position: [max_x - 0.15 * dx, cy],
                radius_mm: 0.9,
                thermal_spokes: None,
            });
        }
    }

    let (current_a, is_ref) = if explicit_current_ua > 0 {
        ((explicit_current_ua as f64) / 1_000_000.0, false)
    } else {
        (NOMINAL_REF_CURRENT_A, true)
    };
    (sources, sinks, current_a, is_ref)
}

fn placement_pos(project: &Project, instance: Id) -> Option<Point> {
    project
        .placements
        .iter()
        .find(|p| p.instance == instance)
        .map(|p| p.position_mm())
}

fn regions_bounds(regions: &[Vec<Vec<Point>>]) -> (f64, f64, f64, f64) {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for region in regions {
        if let Some(outer) = region.first() {
            for p in outer {
                min_x = min_x.min(p[0]);
                min_y = min_y.min(p[1]);
                max_x = max_x.max(p[0]);
                max_y = max_y.max(p[1]);
            }
        }
    }
    if !min_x.is_finite() {
        (0.0, 0.0, 40.0, 30.0)
    } else {
        (min_x, min_y, max_x, max_y)
    }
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
        (
            format!(
                "{} · {} ({})",
                legend.rail_name,
                legend.mode.label(),
                legend.layer_name
            ),
            if legend.buried {
                format!(
                    "{}  ·  {cur}  ·  peel the layers over it to see it",
                    legend.range_text()
                )
            } else {
                format!("{}  ·  {cur}", legend.range_text())
            },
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
    use std::time::{Duration, Instant};

    #[test]
    fn toggle_solves_off_thread_updates_viewport_and_clears_on_off()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut viewport = crate::viewport::Viewport::detached();
        let ctx = egui::Context::default();
        let mut pdn = PdnHeatmapState::default();

        assert!(!pdn.is_active());
        assert!(!viewport.pdn_heatmap_active());

        // Turn on VoltageDrop mode in 3D view -> spawns background solve immediately without blocking.
        pdn.set_mode(PdnOverlayMode::VoltageDrop);
        let t0 = Instant::now();
        pdn.sync_viewport(
            &ctx,
            true,
            engine.opening(),
            engine.revision(),
            engine.project(),
            &mut viewport,
        );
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
            pdn.sync_viewport(
                &ctx,
                true,
                engine.opening(),
                engine.revision(),
                engine.project(),
                &mut viewport,
            );
        }

        let legend = pdn.legend().ok_or("expected legend after solve")?;
        assert_eq!(legend.mode, PdnOverlayMode::VoltageDrop);
        assert_eq!(legend.unit, "mV");
        assert!(legend.range_text().contains("mV"));

        // Verify legend pill paints cleanly in 3D viewport corner.
        let canvas = Rect::from_min_size(Pos2::ZERO, vec2(900.0, 600.0));
        let mut closed = true;
        let _ = crate::test_frame::run(&ctx, egui::RawInput::default(), |ui| {
            closed = show_legend_pill(ui, canvas, &pdn);
        });
        assert!(!closed);

        // Leaving 3D view clears the viewport overlay cleanly.
        pdn.sync_viewport(
            &ctx,
            false,
            engine.opening(),
            engine.revision(),
            engine.project(),
            &mut viewport,
        );
        assert!(
            !viewport.pdn_heatmap_active(),
            "leaving 3D view must clear viewport PDN heatmap"
        );

        // Returning to 3D and switching Off keeps it cleared.
        pdn.set_mode(PdnOverlayMode::Off);
        pdn.sync_viewport(
            &ctx,
            true,
            engine.opening(),
            engine.revision(),
            engine.project(),
            &mut viewport,
        );
        assert!(!viewport.pdn_heatmap_active());
        assert!(pdn.legend().is_none());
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
        let engine = Engine::demo()?;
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
            pdn.sync_viewport(
                &ctx,
                true,
                engine.opening(),
                engine.revision(),
                engine.project(),
                &mut viewport,
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let legend = pdn.legend().ok_or("expected legend")?;
        assert_eq!(legend.mode, PdnOverlayMode::CurrentDensity);
        assert_eq!(legend.unit, "A/mm²");
        assert!(legend.range_text().contains("A/mm²"));
        Ok(())
    }
}
