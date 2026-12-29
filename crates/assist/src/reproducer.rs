//! Opt-in structurally anonymized SparkRoute stuck-route reproducer builder
//! and uploader (`POST /v1/telemetry/sparkroute-reproducer`, contract 1.9).
//!
//! Privacy invariants:
//! - Strips ALL reference designators, net names, part values, MPNs, project
//!   title, author metadata, floorplan/corridor names, and file paths.
//! - Keeps ONLY integer-nanometre geometry, layer bitmasks, numeric net/pad
//!   indices, anonymized electrical class hints, and whitelisted machine
//!   diagnostic codes.
//! - Strictly blocked whenever `eu-sovereign` privacy mode or Hub project
//!   `locked_sovereign` (NDA lock) is active.
use crate::hub_review::{AiPrivacyMode, HubError, HubTransport};
use crate::model::keys::Secret;
use sparksmith_core::ids::Id;
use sparksmith_core::layout::autoroute::AutorouteReport;
use sparksmith_core::layout::autoroute::diagnostics::{ReturnPathBreakKind, RouteDiagnostics};
use sparksmith_core::layout::{CopperGraph, placed_courtyards, placed_keepouts, placed_pads};
use sparksmith_core::library::{HoleShape, PadCopper, PadShape};
use sparksmith_core::model::board::{BoardShape, SolvedBoard, flatten as flatten_outline};
use sparksmith_core::model::fill::KeepoutLayers;
use sparksmith_core::model::{CopperLayer, Layer, Project};
use sparksmith_core::rules::CopperObject;
use sparksmith_hub_contract::limits::{
    MAX_REPRO_DIAGNOSTIC_CODES, MAX_REPRO_LAYERS, MAX_REPRO_NETS, MAX_REPRO_OBSTACLES,
    MAX_REPRO_OUTLINE_VERTICES, MAX_REPRO_PADS,
};
use sparksmith_hub_contract::route::Route;
use sparksmith_hub_contract::sparkroute_repro::{
    AnonNet, AnonNetClass, AnonObstacle, AnonObstacleKind, AnonPad, AnonPadShape, AnonRouteRules,
    ReproducerReceipt, STUCK_ROUTE_REPRO_FORMAT_VERSION, StuckRouteReproducer,
};
use std::collections::{BTreeMap, BTreeSet};

/// Type alias matching the Beta 2.0 specification naming.
pub type SparkrouteReproducerUpload = StuckRouteReproducer;

const NM_PER_MM: f64 = 1_000_000.0;
const FALLBACK_TRACE_WIDTH_NM: i64 = 150_000;
const FALLBACK_CLEARANCE_NM: i64 = 150_000;
const FALLBACK_VIA_DRILL_NM: i64 = 300_000;
const FALLBACK_VIA_DIAMETER_NM: i64 = 600_000;

/// Errors when building or uploading an anonymized stuck-route reproducer.
#[derive(Debug, thiserror::Error)]
pub enum ReproError {
    #[error("Blocked by NDA / EU Sovereign policy: {0}")]
    BlockedByPolicy(String),
    #[error("reproducer failed contract validation: {0}")]
    Invalid(String),
    #[error("{0}")]
    Hub(#[from] HubError),
}

/// Reason why uploading a stuck-route reproducer is blocked by privacy policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReproBlockedReason {
    pub message: String,
}

/// Strictly enforce that stuck-route reproducer upload is disabled whenever
/// `eu-sovereign` privacy mode or Hub NDA lock (`locked_sovereign`) is active.
pub fn check_reproducer_upload_allowed(
    privacy_mode: AiPrivacyMode,
    locked_sovereign: bool,
) -> Result<(), ReproBlockedReason> {
    if locked_sovereign {
        return Err(ReproBlockedReason {
            message: "Disabled: this Hub project is hard-locked to EU Sovereign / NDA mode. No board geometry may leave this device."
                .into(),
        });
    }
    if privacy_mode == AiPrivacyMode::EuSovereign {
        return Err(ReproBlockedReason {
            message: "Disabled while EU Sovereign privacy mode is active. Switch off EU Sovereign mode only if this board is not under NDA."
                .into(),
        });
    }
    Ok(())
}

/// Human-readable inspection summary shown to the user before opt-in upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnonymizedReproSummary {
    pub layer_count: u8,
    pub pad_count: usize,
    pub obstacle_count: usize,
    pub net_count: usize,
    pub open_net_count: usize,
    pub diagnostic_code_count: usize,
    pub json_bytes: usize,
}

/// Built anonymized reproducer together with its inspectable JSON preview and summary.
#[derive(Clone, Debug)]
pub struct AnonymizedReproBundle {
    pub payload: SparkrouteReproducerUpload,
    pub summary: AnonymizedReproSummary,
    pub json_preview: String,
}

fn mm_to_nm(mm: f64) -> i64 {
    if mm.is_finite() {
        (mm * NM_PER_MM).round() as i64
    } else {
        0
    }
}

fn copper_layer_index(layers: &[CopperLayer], layer: CopperLayer) -> Option<u32> {
    layers
        .iter()
        .position(|l| *l == layer)
        .and_then(|i| u32::try_from(i).ok())
}

fn copper_layer_bit(layers: &[CopperLayer], layer: CopperLayer) -> u32 {
    copper_layer_index(layers, layer)
        .filter(|&i| i < 32)
        .map_or(1u32, |i| 1u32 << i)
}

fn all_layers_mask(layer_count: u8) -> u32 {
    if layer_count >= 32 {
        u32::MAX
    } else if layer_count == 0 {
        1
    } else {
        (1u32 << layer_count) - 1
    }
}

fn infer_net_class(project: &Project, net_id: Id, diff_pair_partner: Option<u32>) -> AnonNetClass {
    if diff_pair_partner.is_some() {
        return AnonNetClass::DiffPair;
    }
    if project
        .floorplan
        .power
        .iter()
        .any(|p| p.return_net == Some(net_id))
    {
        return AnonNetClass::Ground;
    }
    if project.floorplan.power.iter().any(|p| p.net == net_id) {
        return AnonNetClass::Power;
    }
    if let Some(net) = project.nets.iter().find(|n| n.id == net_id) {
        let upper = net.name.to_ascii_uppercase();
        if upper == "GND"
            || upper.starts_with("GND")
            || upper.ends_with("_GND")
            || upper == "VSS"
            || upper == "AGND"
            || upper == "DGND"
        {
            return AnonNetClass::Ground;
        }
        if upper.starts_with("VCC")
            || upper.starts_with("VDD")
            || upper.starts_with("VBUS")
            || upper.starts_with("+3V")
            || upper.starts_with("+5V")
            || upper.starts_with("3V3")
            || upper.starts_with("5V")
            || upper.starts_with("VIN")
        {
            return AnonNetClass::Power;
        }
    }
    AnonNetClass::Signal
}

/// Build a structurally anonymized [`SparkrouteReproducerUpload`] from `project`
/// and optional autoroute report / [`RouteDiagnostics`].
///
/// Guarantees ZERO designators, net names, MPNs, project titles, author strings,
/// corridor/area names, or file paths survive into the output payload.
pub fn build_anonymized_reproducer(
    project: &Project,
    report: Option<&AutorouteReport>,
    diagnostics: Option<&RouteDiagnostics>,
) -> Result<AnonymizedReproBundle, ReproError> {
    let layers = project.stackup.layers();
    let layer_count = (layers.len().clamp(1, usize::from(MAX_REPRO_LAYERS))) as u8;
    let all_mask = all_layers_mask(layer_count);

    // 1. Board outline vertices in integer nanometres.
    let solved = match &project.board_shape {
        BoardShape::Rectangle => SolvedBoard::rectangle(project.board_size),
        BoardShape::Sketch(sk) => sk.solved.clone(),
    };
    let mut board_outline_nm: Vec<[i64; 2]> = flatten_outline(&solved.outer, 0.1)
        .into_iter()
        .take(MAX_REPRO_OUTLINE_VERTICES)
        .map(|p| [mm_to_nm(p[0]), mm_to_nm(p[1])])
        .collect();
    if board_outline_nm.len() < 3 {
        let size = project.board_size_mm();
        let w = mm_to_nm(size[0]).max(1_000_000);
        let h = mm_to_nm(size[1]).max(1_000_000);
        board_outline_nm = vec![[0, 0], [w, 0], [w, h], [0, h]];
    }

    // 2. Deterministic anonymized net index table (net Id -> 0..N, stripping net names).
    let mut sorted_net_ids: Vec<Id> = project.nets.iter().map(|n| n.id).collect();
    sorted_net_ids.sort_unstable();
    sorted_net_ids.dedup();
    sorted_net_ids.truncate(MAX_REPRO_NETS);
    let net_id_to_idx: BTreeMap<Id, u32> = sorted_net_ids
        .iter()
        .enumerate()
        .filter_map(|(idx, &id)| u32::try_from(idx).ok().map(|u| (id, u)))
        .collect();

    // Diff-pair partner index lookup (purely numeric).
    let mut diff_partners: BTreeMap<u32, u32> = BTreeMap::new();
    for pair in &project.rules.diff_pairs {
        if let (Some(&p_idx), Some(&n_idx)) = (
            net_id_to_idx.get(&pair.positive),
            net_id_to_idx.get(&pair.negative),
        ) {
            diff_partners.insert(p_idx, n_idx);
            diff_partners.insert(n_idx, p_idx);
        }
    }

    let mut nets: Vec<AnonNet> = sorted_net_ids
        .iter()
        .enumerate()
        .map(|(i, &net_id)| {
            let idx = i as u32;
            let partner = diff_partners.get(&idx).copied();
            AnonNet {
                pad_indices: Vec::new(),
                trace_width_nm: None,
                clearance_nm: None,
                diff_pair_partner: partner,
                net_class: infer_net_class(project, net_id, partner),
            }
        })
        .collect();

    // 3. Anonymized pads (no designator, no pin label, no net name).
    let mut pads: Vec<AnonPad> = Vec::new();
    for placed in placed_pads(project) {
        if pads.len() >= MAX_REPRO_PADS {
            break;
        }
        let local_center = placed.pad.position.to_mm_f64();
        let board_center = placed.transform.apply(local_center);
        let (width_nm, height_nm, shape) = match &placed.pad.shape {
            PadShape::Rect { size } => (
                size.x_nm.get().abs().max(1),
                size.y_nm.get().abs().max(1),
                AnonPadShape::Rect,
            ),
            PadShape::RoundRect { size, .. } => (
                size.x_nm.get().abs().max(1),
                size.y_nm.get().abs().max(1),
                AnonPadShape::RoundRect,
            ),
            PadShape::Circle { diameter_nm } => {
                let d = diameter_nm.get().abs().max(1);
                (d, d, AnonPadShape::Circle)
            }
            PadShape::Oblong { size } => (
                size.x_nm.get().abs().max(1),
                size.y_nm.get().abs().max(1),
                AnonPadShape::Oval,
            ),
            PadShape::Custom { outline } => {
                let pts = flatten_outline(outline, 0.05);
                let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
                let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
                for p in pts {
                    min_x = min_x.min(p[0]);
                    min_y = min_y.min(p[1]);
                    max_x = max_x.max(p[0]);
                    max_y = max_y.max(p[1]);
                }
                let w = if min_x.is_finite() {
                    mm_to_nm(max_x - min_x).max(1)
                } else {
                    100_000
                };
                let h = if min_y.is_finite() {
                    mm_to_nm(max_y - min_y).max(1)
                } else {
                    100_000
                };
                (w, h, AnonPadShape::Rect)
            }
        };

        let layer_mask = match placed.pad.kind.copper() {
            PadCopper::Through => all_mask,
            PadCopper::OneSide | PadCopper::None => match placed.layer {
                Layer::Top => copper_layer_bit(&layers, CopperLayer::Top),
                Layer::Bottom => copper_layer_bit(&layers, CopperLayer::Bottom),
            },
        } & all_mask;
        let layer_mask = if layer_mask == 0 { 1 } else { layer_mask };

        let drill_nm = placed.pad.hole.as_ref().map(|h| match h.shape {
            HoleShape::Round { diameter_nm } => diameter_nm.get().abs().max(1),
            HoleShape::Slot { width_nm, .. } => width_nm.get().abs().max(1),
            HoleShape::Rect {
                width_nm,
                length_nm,
                ..
            } => width_nm.min(length_nm).get().abs().max(1),
        });
        let net_index = placed.net.and_then(|id| net_id_to_idx.get(&id).copied());
        let pad_idx = pads.len() as u32;
        if let Some(ni) = net_index
            && let Some(net) = nets.get_mut(ni as usize)
        {
            net.pad_indices.push(pad_idx);
        }
        pads.push(AnonPad {
            x_nm: mm_to_nm(board_center[0]),
            y_nm: mm_to_nm(board_center[1]),
            width_nm,
            height_nm,
            layer_mask,
            drill_nm,
            net_index,
            shape,
        });
    }

    // 4. Anonymized obstacles: cutouts, board & footprint keepouts, courtyards,
    //    pre-routed tracks & vias, and floorplan corridors/areas (pure nm geometry).
    let mut obstacles: Vec<AnonObstacle> = Vec::new();
    let mut push_obs = |obs: AnonObstacle| {
        if obstacles.len() < MAX_REPRO_OBSTACLES && obs.vertices_nm.len() >= 2 {
            obstacles.push(obs);
        }
    };

    for cutout in &solved.cutouts {
        let verts: Vec<[i64; 2]> = flatten_outline(&cutout.outline, 0.1)
            .into_iter()
            .take(MAX_REPRO_OUTLINE_VERTICES)
            .map(|p| [mm_to_nm(p[0]), mm_to_nm(p[1])])
            .collect();
        push_obs(AnonObstacle {
            layer_mask: all_mask,
            vertices_nm: verts,
            width_nm: None,
            net_index: None,
            kind: AnonObstacleKind::Cutout,
        });
    }

    let keepout_mask = |kl: &KeepoutLayers| -> u32 {
        match kl {
            KeepoutLayers::All => all_mask,
            KeepoutLayers::Only(list) => {
                let mut m = 0u32;
                for &cl in list {
                    m |= copper_layer_bit(&layers, cl);
                }
                if m == 0 { all_mask } else { m & all_mask }
            }
        }
    };

    for ko in project
        .keepouts
        .iter()
        .chain(placed_keepouts(project).iter().map(|pk| &pk.keepout))
    {
        let verts: Vec<[i64; 2]> = flatten_outline(&ko.outline, 0.1)
            .into_iter()
            .take(MAX_REPRO_OUTLINE_VERTICES)
            .map(|p| [mm_to_nm(p[0]), mm_to_nm(p[1])])
            .collect();
        push_obs(AnonObstacle {
            layer_mask: keepout_mask(&ko.layers),
            vertices_nm: verts,
            width_nm: None,
            net_index: None,
            kind: AnonObstacleKind::Keepout,
        });
    }

    for cy in placed_courtyards(project) {
        let verts: Vec<[i64; 2]> = cy
            .shape
            .flatten(0.1)
            .into_iter()
            .take(MAX_REPRO_OUTLINE_VERTICES)
            .map(|p| [mm_to_nm(p[0]), mm_to_nm(p[1])])
            .collect();
        let mask = copper_layer_bit(&layers, CopperLayer::from(cy.layer)) & all_mask;
        push_obs(AnonObstacle {
            layer_mask: if mask == 0 { 1 } else { mask },
            vertices_nm: verts,
            width_nm: None,
            net_index: None,
            kind: AnonObstacleKind::Courtyard,
        });
    }

    // Floorplan corridors (pure spine geometry & width_nm, zero names).
    for fl_layer in &project.floorplan.layers {
        let mask = copper_layer_bit(&layers, fl_layer.layer) & all_mask;
        let mask = if mask == 0 { 1 } else { mask };
        for corridor in &fl_layer.corridors {
            let verts: Vec<[i64; 2]> = corridor
                .spine
                .iter()
                .take(MAX_REPRO_OUTLINE_VERTICES)
                .map(|p| [p.x_nm.get(), p.y_nm.get()])
                .collect();
            push_obs(AnonObstacle {
                layer_mask: mask,
                vertices_nm: verts,
                width_nm: Some(corridor.width_nm.get().max(0)),
                net_index: None,
                kind: AnonObstacleKind::Keepout,
            });
        }
    }

    // Pre-routed copper traces & vias (pure geometry + anonymized net_index).
    for track in &project.tracks {
        let mask = copper_layer_bit(&layers, track.layer) & all_mask;
        push_obs(AnonObstacle {
            layer_mask: if mask == 0 { 1 } else { mask },
            vertices_nm: vec![
                [track.start.x_nm.get(), track.start.y_nm.get()],
                [track.end.x_nm.get(), track.end.y_nm.get()],
            ],
            width_nm: Some(track.width_nm.get().max(0)),
            net_index: net_id_to_idx.get(&track.net).copied(),
            kind: AnonObstacleKind::PreRoutedTrace,
        });
    }
    for via in &project.vias {
        let x = via.position.x_nm.get();
        let y = via.position.y_nm.get();
        let r = (via.diameter_nm.get() / 2).max(1);
        push_obs(AnonObstacle {
            layer_mask: all_mask,
            vertices_nm: vec![[x - r, y], [x + r, y]],
            width_nm: Some(via.diameter_nm.get().max(0)),
            net_index: net_id_to_idx.get(&via.net).copied(),
            kind: AnonObstacleKind::PreRoutedVia,
        });
    }

    // 5. Design rules in integer nanometres (with safe positive fallbacks).
    let eff = project.rules.effective();
    let min_trace_width_nm = eff.copper.track_width_min_nm.get();
    let min_trace_width_nm = if min_trace_width_nm > 0 {
        min_trace_width_nm
    } else {
        FALLBACK_TRACE_WIDTH_NM
    };
    let min_clearance_nm = mm_to_nm(
        eff.copper
            .clearance
            .get(CopperObject::Track, CopperObject::Track),
    )
    .max(0);
    let min_clearance_nm = if min_clearance_nm > 0 {
        min_clearance_nm
    } else {
        FALLBACK_CLEARANCE_NM
    };
    let min_via_drill_nm = eff.holes.drill_min_nm.get().max(0);
    let min_via_drill_nm = if min_via_drill_nm > 0 {
        min_via_drill_nm
    } else {
        FALLBACK_VIA_DRILL_NM
    };
    let min_via_diameter_nm = eff
        .holes
        .via_diameter_default_nm
        .get()
        .max(min_via_drill_nm + 2 * eff.holes.via_annular_ring_min_nm.get().max(0))
        .max(min_via_drill_nm);
    let min_via_diameter_nm = if min_via_diameter_nm > 0 {
        min_via_diameter_nm
    } else {
        FALLBACK_VIA_DIAMETER_NM
    };
    let edge_clearance_nm = mm_to_nm(
        eff.copper
            .clearance
            .get(CopperObject::Track, CopperObject::BoardEdge),
    )
    .max(0);
    let rules = AnonRouteRules {
        min_trace_width_nm,
        min_clearance_nm,
        min_via_drill_nm,
        min_via_diameter_nm,
        edge_clearance_nm,
    };

    // 6. Open (unconverged) net indices.
    let mut open_set: BTreeSet<u32> = BTreeSet::new();
    if let Some(rep) = report {
        for nr in &rep.nets {
            if nr.open_connections > 0
                && let Some(&idx) = net_id_to_idx.get(&nr.net)
            {
                open_set.insert(idx);
            }
        }
    }
    if open_set.is_empty() {
        let graph = CopperGraph::of(project);
        for aw in graph.airwires() {
            if let Some(&idx) = net_id_to_idx.get(&aw.0.net) {
                open_set.insert(idx);
            }
        }
    }
    let open_net_indices: Vec<u32> = open_set.into_iter().collect();

    // 7. Strict whitelisted ASCII machine diagnostic codes (ZERO prose or names!).
    let mut codes: BTreeSet<String> = BTreeSet::new();
    if !open_net_indices.is_empty() {
        codes.insert(format!("open_nets:{}", open_net_indices.len()));
    }
    let diag = diagnostics.or_else(|| report.and_then(|r| r.diagnostics.as_ref()));
    if let Some(d) = diag {
        for po in &d.portal_overflows {
            let l_idx = copper_layer_index(&layers, po.layer).unwrap_or(0);
            codes.insert(format!("portal_overflow:l{l_idx}"));
        }
        for cor in &d.corridors {
            if cor.open_nets > 0 || cor.required_width_mm > cor.planned_width_mm {
                let l_idx = copper_layer_index(&layers, cor.layer).unwrap_or(0);
                codes.insert(format!("corridor_congestion:l{l_idx}"));
            }
        }
        for sat in &d.layer_saturation {
            if sat.saturation_ratio >= 0.85 {
                let l_idx = copper_layer_index(&layers, sat.layer).unwrap_or(0);
                codes.insert(format!("layer_saturated:l{l_idx}"));
            }
        }
        if !d.bottleneck_parts.is_empty() {
            codes.insert(format!("bottleneck_parts:{}", d.bottleneck_parts.len()));
        }
        for rpb in &d.return_path_breaks {
            match rpb.kind {
                ReturnPathBreakKind::Gap => {
                    codes.insert("return_path_break:gap".into());
                }
                ReturnPathBreakKind::Split => {
                    codes.insert("return_path_break:split".into());
                }
            }
        }
        for core in &d.unsat_cores {
            let kind = if core.verified_minimal {
                "minimal"
            } else {
                "approx"
            };
            codes.insert(format!(
                "unsat_core:{kind}:n{}",
                core.conflicting_nets.len()
            ));
        }
    }
    let diagnostic_codes: Vec<String> =
        codes.into_iter().take(MAX_REPRO_DIAGNOSTIC_CODES).collect();

    let payload = StuckRouteReproducer {
        format_version: STUCK_ROUTE_REPRO_FORMAT_VERSION,
        layer_count,
        board_outline_nm,
        pads,
        obstacles,
        nets,
        rules,
        open_net_indices,
        diagnostic_codes,
    };
    payload
        .check()
        .map_err(|e| ReproError::Invalid(e.to_string()))?;

    let json_preview = serde_json::to_string_pretty(&payload)
        .map_err(|e| ReproError::Invalid(format!("failed to encode JSON preview: {e}")))?;
    let summary = AnonymizedReproSummary {
        layer_count: payload.layer_count,
        pad_count: payload.pads.len(),
        obstacle_count: payload.obstacles.len(),
        net_count: payload.nets.len(),
        open_net_count: payload.open_net_indices.len(),
        diagnostic_code_count: payload.diagnostic_codes.len(),
        json_bytes: json_preview.len(),
    };

    Ok(AnonymizedReproBundle {
        payload,
        summary,
        json_preview,
    })
}

/// Authenticated HTTP client for `POST /v1/telemetry/sparkroute-reproducer` (1.9).
#[derive(Clone)]
pub struct HubReproducerClient {
    transport: HubTransport,
}

impl HubReproducerClient {
    pub fn from_keychain(registry_url: &str) -> Result<Self, ReproError> {
        Ok(Self {
            transport: HubTransport::from_keychain(registry_url)?,
        })
    }

    pub fn new(registry_url: &str, token: Secret) -> Result<Self, ReproError> {
        Ok(Self {
            transport: HubTransport::new(registry_url, token)?,
        })
    }

    /// Upload an anonymized [`SparkrouteReproducerUpload`] to
    /// `POST /v1/telemetry/sparkroute-reproducer`, strictly enforcing the
    /// `eu-sovereign` / NDA lock guard before sending any bytes.
    pub fn upload_reproducer(
        &self,
        repro: &SparkrouteReproducerUpload,
        privacy_mode: AiPrivacyMode,
        locked_sovereign: bool,
    ) -> Result<ReproducerReceipt, ReproError> {
        if let Err(blocked) = check_reproducer_upload_allowed(privacy_mode, locked_sovereign) {
            return Err(ReproError::BlockedByPolicy(blocked.message));
        }
        repro
            .check()
            .map_err(|e| ReproError::Invalid(e.to_string()))?;
        let body = serde_json::to_vec(repro)
            .map_err(|e| ReproError::Invalid(format!("cannot encode reproducer JSON: {e}")))?;
        let receipt: ReproducerReceipt = self
            .transport
            .json(&Route::SparkrouteReproducers, Some(&body))?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;
    use sparksmith_core::layout::autoroute::diagnostics::{
        BottleneckPart, CorridorTelemetry, PortalOverflow, ReturnPathBreak,
    };
    use sparksmith_core::layout::autoroute::topo::CutObstacle;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::time::Duration;

    fn read_http_request(stream: &mut TcpStream) -> String {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            match stream.read(&mut chunk) {
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => return String::from_utf8_lossy(&raw).into_owned(),
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
            }
            if raw.len() > 256 * 1024 {
                break raw.len();
            }
        };
        if header_end + 4 <= raw.len() {
            let header_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let content_len: usize = header_text
                .split("\r\n")
                .skip(1)
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let total_needed = header_end + 4 + content_len;
            while raw.len() < total_needed {
                match stream.read(&mut chunk) {
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&chunk[..n]),
                }
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    #[test]
    fn anonymizer_strips_all_sensitive_strings_and_passes_contract_check()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();

        // Inject unmistakable sensitive strings across project metadata,
        // designators, net names, and diagnostics.
        let secret_project = "PROJECT_TITAN_CLASSIFIED_2026";
        let secret_author = "Jane_Secret_Engineer_NDA";
        let secret_path = "/Users/jane/top-secret-hardware/titan.sparksmith";
        let secret_des = "U_CLASSIFIED_99";
        let secret_net = "USB_SECRET_DIFF_DP";
        let secret_corridor = "CORRIDOR_SECRET_ALPHA";

        project.name = secret_project.into();
        project.properties.company = secret_author.into();
        project.properties.title = secret_path.into();
        if let Some(inst) = project.instances.first_mut() {
            inst.designator = secret_des.into();
        }
        if let Some(net) = project.nets.first_mut() {
            net.name = secret_net.into();
        }

        let net_id = project.nets.first().map(|n| n.id).unwrap_or(1);
        let inst_id = project.instances.first().map(|i| i.id).unwrap_or(1);
        let diag = RouteDiagnostics {
            portal_overflows: vec![PortalOverflow {
                layer: CopperLayer::Top,
                portal_id: 7,
                portal: format!("Portal near {secret_des} and {secret_net}"),
                midpoint: [10.0, 10.0],
                clear_width_mm: 0.2,
                demand_mm: 0.5,
                overflow_mm: 0.3,
                nets: vec![net_id],
                side_a: CutObstacle {
                    label: secret_des.into(),
                    object: None,
                    net: Some(net_id),
                },
                side_b: CutObstacle {
                    label: secret_net.into(),
                    object: None,
                    net: Some(net_id),
                },
            }],
            corridors: vec![CorridorTelemetry {
                corridor_id: 1,
                name: secret_corridor.into(),
                layer: CopperLayer::Top,
                fast_lane: false,
                planned_width_mm: 0.5,
                required_width_mm: 1.0,
                member_nets: 2,
                routed_nets: 1,
                open_nets: 1,
                nets_left_corridor: vec![net_id],
                via_count: 1,
            }],
            layer_saturation: vec![],
            bottleneck_parts: vec![BottleneckPart {
                instance: inst_id,
                designator: secret_des.into(),
                position: [12.0, 14.0],
                rotation_deg: 0.0,
                cut_hits: 3,
                affected_nets: vec![net_id],
                suggested_shift_mm: None,
                best_rotation_deg: None,
                crossing_reduction: 0,
                hpwl_delta_mm: 0.0,
                swappable_pin_note: Some(format!("Swap on {secret_des}")),
            }],
            return_path_breaks: vec![ReturnPathBreak {
                net: net_id,
                net_name: secret_net.into(),
                layer: CopperLayer::Top,
                ref_layer: CopperLayer::Bottom,
                kind: ReturnPathBreakKind::Gap,
                track: 1,
                gap_mm: 0.4,
                point: [15.0, 15.0],
            }],
            unsat_cores: vec![],
            repair_options: vec![],
            blueprint_adherence: vec![],
        };

        let bundle = build_anonymized_reproducer(&project, None, Some(&diag))?;
        bundle.payload.check()?;
        assert!(bundle.payload.layer_count >= 2);
        assert!(bundle.payload.board_outline_nm.len() >= 3);
        assert!(!bundle.payload.pads.is_empty());
        assert!(
            bundle
                .payload
                .diagnostic_codes
                .contains(&"portal_overflow:l0".to_owned())
        );
        assert!(
            bundle
                .payload
                .diagnostic_codes
                .contains(&"return_path_break:gap".to_owned())
        );
        assert!(
            bundle
                .payload
                .diagnostic_codes
                .contains(&"corridor_congestion:l0".to_owned())
        );

        let json = &bundle.json_preview;
        for forbidden in [
            secret_project,
            secret_author,
            secret_path,
            secret_des,
            secret_net,
            secret_corridor,
            "R1",
            "R2",
            "U1",
            "sparksmith",
        ] {
            assert!(
                !json.contains(forbidden),
                "sensitive string '{forbidden}' leaked into anonymized reproducer JSON!"
            );
        }
        Ok(())
    }

    #[test]
    fn eu_sovereign_and_nda_lock_strictly_block_reproducer_upload()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(check_reproducer_upload_allowed(AiPrivacyMode::EuSovereign, false).is_err());
        assert!(check_reproducer_upload_allowed(AiPrivacyMode::EuHybrid, true).is_err());
        assert!(check_reproducer_upload_allowed(AiPrivacyMode::Frontier, true).is_err());
        assert!(check_reproducer_upload_allowed(AiPrivacyMode::EuHybrid, false).is_ok());
        assert!(check_reproducer_upload_allowed(AiPrivacyMode::Frontier, false).is_ok());

        let engine = Engine::demo()?;
        let bundle = build_anonymized_reproducer(engine.project(), None, None)?;
        let client =
            HubReproducerClient::new("http://127.0.0.1:1", Secret::new("tok").ok_or("secret")?)?;
        // Must fail BEFORE attempting any network call when sovereign/NDA locked.
        let blocked = client.upload_reproducer(&bundle.payload, AiPrivacyMode::EuSovereign, false);
        assert!(matches!(blocked, Err(ReproError::BlockedByPolicy(_))));
        let locked = client.upload_reproducer(&bundle.payload, AiPrivacyMode::Frontier, true);
        assert!(matches!(locked, Err(ReproError::BlockedByPolicy(_))));
        Ok(())
    }

    #[test]
    fn uploader_posts_to_sparkroute_reproducer_endpoint() -> Result<(), Box<dyn std::error::Error>>
    {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let req = read_http_request(&mut stream);
                assert!(
                    req.starts_with("POST /v1/telemetry/sparkroute-reproducer"),
                    "unexpected request: {req}"
                );
                let body = r#"{"id":"repro-42","received_at":1770000100}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Write);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                let mut drain = [0u8; 256];
                while matches!(stream.read(&mut drain), Ok(n) if n > 0) {}
            }
        });

        let engine = Engine::demo()?;
        let bundle = build_anonymized_reproducer(engine.project(), None, None)?;
        let client = HubReproducerClient::new(
            &format!("http://{addr}"),
            Secret::new("tok").ok_or("secret")?,
        )?;
        let receipt = client.upload_reproducer(&bundle.payload, AiPrivacyMode::EuHybrid, false)?;
        assert_eq!(receipt.id, "repro-42");
        assert_eq!(receipt.received_at, 1_770_000_100);
        let _ = server.join();
        Ok(())
    }
}
