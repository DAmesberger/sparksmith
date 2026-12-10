//! Structurally anonymized SparkRoute stuck-route reproducers and opt-in
//! post-turn telemetry metrics (B2-5 Loop 2, contract 1.9).
//!
//! By construction, [`StuckRouteReproducer`] contains **zero** free-text net
//! names, reference designators, MPNs, component descriptions, or silkscreen
//! strings — only integer nanometre geometry, layer bitmasks, numeric indices,
//! and strict machine diagnostic codes.
use crate::limits::{
    MAX_REPRO_DIAGNOSTIC_CODE_LEN, MAX_REPRO_DIAGNOSTIC_CODES, MAX_REPRO_LAYERS, MAX_REPRO_NETS,
    MAX_REPRO_OBSTACLES, MAX_REPRO_OUTLINE_VERTICES, MAX_REPRO_PADS,
};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Current [`StuckRouteReproducer`] format version.
pub const STUCK_ROUTE_REPRO_FORMAT_VERSION: u8 = 1;

/// Geometric shape of an anonymized pad (1.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnonPadShape {
    #[default]
    Rect,
    Circle,
    Oval,
    RoundRect,
}

/// Structurally anonymized pad geometry (no refdes, no pin name, no net name; 1.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnonPad {
    /// Center X coordinate in nanometres.
    pub x_nm: i64,
    /// Center Y coordinate in nanometres.
    pub y_nm: i64,
    /// Pad width in nanometres (must be > 0).
    pub width_nm: i64,
    /// Pad height in nanometres (must be > 0).
    pub height_nm: i64,
    /// Bitmask of copper layers occupied by this pad (bit 0 = top copper).
    pub layer_mask: u32,
    /// Optional plated drill diameter in nanometres for through-hole pads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drill_nm: Option<i64>,
    /// Index into [`StuckRouteReproducer::nets`], or `None` for an unconnected pad.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_index: Option<u32>,
    #[serde(default)]
    pub shape: AnonPadShape,
}

/// Kind of anonymized routing obstacle (1.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnonObstacleKind {
    #[default]
    Keepout,
    PreRoutedTrace,
    PreRoutedVia,
    Cutout,
    Courtyard,
}

/// Structurally anonymized routing obstacle (1.9).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnonObstacle {
    /// Bitmask of copper layers blocked by this obstacle.
    pub layer_mask: u32,
    /// Polygon or polyline vertices `[x_nm, y_nm]` in nanometres.
    pub vertices_nm: Vec<[i64; 2]>,
    /// Optional stroke/clearance width in nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_nm: Option<i64>,
    /// Optional owning net index into [`StuckRouteReproducer::nets`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_index: Option<u32>,
    #[serde(default)]
    pub kind: AnonObstacleKind,
}

/// Anonymized electrical class hint for a net (no net name; 1.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnonNetClass {
    #[default]
    Signal,
    Power,
    Ground,
    DiffPair,
    HighSpeed,
}

/// Structurally anonymized net identified solely by its index (1.9).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnonNet {
    /// Indices into [`StuckRouteReproducer::pads`].
    pub pad_indices: Vec<u32>,
    /// Optional per-net trace width override in nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_width_nm: Option<i64>,
    /// Optional per-net clearance override in nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clearance_nm: Option<i64>,
    /// Optional partner net index for differential pairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_pair_partner: Option<u32>,
    #[serde(default)]
    pub net_class: AnonNetClass,
}

/// Global anonymized routing design rules in nanometres (1.9).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnonRouteRules {
    pub min_trace_width_nm: i64,
    pub min_clearance_nm: i64,
    pub min_via_drill_nm: i64,
    pub min_via_diameter_nm: i64,
    #[serde(default)]
    pub edge_clearance_nm: i64,
}

/// Structurally anonymized stuck-route reproducer sent to
/// `POST /v1/telemetry/sparkroute-reproducer` (B2-5 Loop 2, contract 1.9).
///
/// Contains **no** free-text net names, reference designators, MPNs, or
/// silkscreen strings anywhere in its schema.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckRouteReproducer {
    /// Must be [`STUCK_ROUTE_REPRO_FORMAT_VERSION`] (`1`).
    pub format_version: u8,
    /// Number of copper layers (`1..=32`).
    pub layer_count: u8,
    /// Board outline polygon vertices `[x_nm, y_nm]` in nanometres.
    pub board_outline_nm: Vec<[i64; 2]>,
    pub pads: Vec<AnonPad>,
    pub obstacles: Vec<AnonObstacle>,
    pub nets: Vec<AnonNet>,
    pub rules: AnonRouteRules,
    /// Indices into [`Self::nets`] that failed to converge.
    pub open_net_indices: Vec<u32>,
    /// Machine-readable SparkRoute diagnostic codes (no free-text prose).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostic_codes: Vec<String>,
}

impl StuckRouteReproducer {
    /// Validate format version, structural bounds, index integrity, rule
    /// positivity, and machine-code format of `diagnostic_codes`.
    pub fn check(&self) -> Result<()> {
        if self.format_version != STUCK_ROUTE_REPRO_FORMAT_VERSION {
            return Err(Error::Invalid(format!(
                "reproducer format_version {} is not supported ({STUCK_ROUTE_REPRO_FORMAT_VERSION} is)",
                self.format_version
            )));
        }
        if self.layer_count == 0 || self.layer_count > MAX_REPRO_LAYERS {
            return Err(Error::Invalid(format!(
                "layer_count must be in 1..={MAX_REPRO_LAYERS}"
            )));
        }
        if self.board_outline_nm.len() < 3 {
            return Err(Error::Invalid(
                "board_outline_nm must have at least 3 vertices".into(),
            ));
        }
        if self.board_outline_nm.len() > MAX_REPRO_OUTLINE_VERTICES {
            return Err(Error::TooLarge(format!(
                "board_outline_nm exceeds {MAX_REPRO_OUTLINE_VERTICES} vertices"
            )));
        }
        if self.pads.len() > MAX_REPRO_PADS {
            return Err(Error::TooLarge(format!(
                "pads exceeds {MAX_REPRO_PADS} entries"
            )));
        }
        if self.obstacles.len() > MAX_REPRO_OBSTACLES {
            return Err(Error::TooLarge(format!(
                "obstacles exceeds {MAX_REPRO_OBSTACLES} entries"
            )));
        }
        if self.nets.len() > MAX_REPRO_NETS {
            return Err(Error::TooLarge(format!(
                "nets exceeds {MAX_REPRO_NETS} entries"
            )));
        }
        if self.open_net_indices.len() > self.nets.len() {
            return Err(Error::Invalid(
                "open_net_indices exceeds nets length".into(),
            ));
        }
        if self.diagnostic_codes.len() > MAX_REPRO_DIAGNOSTIC_CODES {
            return Err(Error::TooLarge(format!(
                "diagnostic_codes exceeds {MAX_REPRO_DIAGNOSTIC_CODES} entries"
            )));
        }

        if self.rules.min_trace_width_nm <= 0 {
            return Err(Error::Invalid("min_trace_width_nm must be positive".into()));
        }
        if self.rules.min_clearance_nm < 0 {
            return Err(Error::Invalid(
                "min_clearance_nm must be non-negative".into(),
            ));
        }
        if self.rules.min_via_drill_nm < 0 {
            return Err(Error::Invalid(
                "min_via_drill_nm must be non-negative".into(),
            ));
        }
        if self.rules.min_via_diameter_nm < self.rules.min_via_drill_nm {
            return Err(Error::Invalid(
                "min_via_diameter_nm must be >= min_via_drill_nm".into(),
            ));
        }
        if self.rules.edge_clearance_nm < 0 {
            return Err(Error::Invalid(
                "edge_clearance_nm must be non-negative".into(),
            ));
        }

        let valid_layer_mask: u32 = if self.layer_count == 32 {
            u32::MAX
        } else {
            (1u32 << self.layer_count) - 1
        };

        for pad in &self.pads {
            if pad.width_nm <= 0 || pad.height_nm <= 0 {
                return Err(Error::Invalid(
                    "pad width_nm and height_nm must be positive".into(),
                ));
            }
            if pad.layer_mask == 0 || (pad.layer_mask & !valid_layer_mask) != 0 {
                return Err(Error::Invalid(
                    "pad layer_mask must reference layers within layer_count".into(),
                ));
            }
            if let Some(drill) = pad.drill_nm
                && drill <= 0
            {
                return Err(Error::Invalid("pad drill_nm must be positive".into()));
            }
            if let Some(net_idx) = pad.net_index
                && (net_idx as usize) >= self.nets.len()
            {
                return Err(Error::Invalid("pad net_index out of range".into()));
            }
        }

        for obs in &self.obstacles {
            if obs.vertices_nm.len() < 2 {
                return Err(Error::Invalid(
                    "obstacle vertices_nm must have at least 2 points".into(),
                ));
            }
            if obs.vertices_nm.len() > MAX_REPRO_OUTLINE_VERTICES {
                return Err(Error::TooLarge(format!(
                    "obstacle vertices_nm exceeds {MAX_REPRO_OUTLINE_VERTICES} points"
                )));
            }
            if obs.layer_mask == 0 || (obs.layer_mask & !valid_layer_mask) != 0 {
                return Err(Error::Invalid(
                    "obstacle layer_mask must reference layers within layer_count".into(),
                ));
            }
            if let Some(w) = obs.width_nm
                && w < 0
            {
                return Err(Error::Invalid(
                    "obstacle width_nm must be non-negative".into(),
                ));
            }
            if let Some(net_idx) = obs.net_index
                && (net_idx as usize) >= self.nets.len()
            {
                return Err(Error::Invalid("obstacle net_index out of range".into()));
            }
        }

        for net in &self.nets {
            for &pad_idx in &net.pad_indices {
                if (pad_idx as usize) >= self.pads.len() {
                    return Err(Error::Invalid("net pad_index out of range".into()));
                }
            }
            if let Some(w) = net.trace_width_nm
                && w <= 0
            {
                return Err(Error::Invalid("net trace_width_nm must be positive".into()));
            }
            if let Some(c) = net.clearance_nm
                && c < 0
            {
                return Err(Error::Invalid(
                    "net clearance_nm must be non-negative".into(),
                ));
            }
            if let Some(partner) = net.diff_pair_partner
                && (partner as usize) >= self.nets.len()
            {
                return Err(Error::Invalid("net diff_pair_partner out of range".into()));
            }
        }

        for &open_idx in &self.open_net_indices {
            if (open_idx as usize) >= self.nets.len() {
                return Err(Error::Invalid("open_net_indices entry out of range".into()));
            }
        }

        for code in &self.diagnostic_codes {
            check_machine_code(code, "diagnostic_code")?;
        }

        Ok(())
    }
}

/// Receipt returned by `POST /v1/telemetry/sparkroute-reproducer` (1.9).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReproducerReceipt {
    pub id: String,
    /// Seconds since the Unix epoch.
    pub received_at: u64,
}

/// Opt-in lightweight post-turn client timing & diagnostics ping sent to
/// `POST /v1/telemetry/turn-metrics` (contract 1.9; zero PII or prompt text).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnMetrics {
    /// Optional opaque run correlation identifier (random UUID / token).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// 1-based inner turn index within the run.
    #[serde(default)]
    pub turn: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoroute_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drc_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_frame_stall_ms: Option<u64>,
    /// Histogram of `describe` calls by catalog verb (e.g. `"plan.propose": 2`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub describe_counts: BTreeMap<String, u32>,
    /// Structured stop reason (`converged`, `user_stop`, `user_paused`, `timeout`, `max_steps`, `error`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// Post-turn ERC error count (optional, zero PII / geometry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub erc_errors: Option<u32>,
    /// Post-turn DRC error count (optional, zero PII / geometry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drc_errors: Option<u32>,
    /// Post-turn count of routable nets with open airwires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_nets: Option<u32>,
    /// Post-turn count of fully routed nets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routed_nets: Option<u32>,
    /// Post-turn count of schematic instances not yet placed on the PCB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unplaced_components: Option<u32>,
    /// Number of parallel subagents executed during this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_count: Option<u32>,
    /// Total character length of distilled subagent decisions returned to the coordinator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_decision_chars: Option<u32>,
    /// Whether a `board_clone` subagent candidate changeset was applied during this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_winner_applied: Option<bool>,
    /// Whether the user injected a mid-run steering note during this turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_steered: Option<bool>,
    /// Whether the user undid the previous/current AI turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_undid: Option<bool>,
}

impl TurnMetrics {
    /// Validate that every string token is a bounded machine code (no free text).
    pub fn check(&self) -> Result<()> {
        if let Some(run_id) = &self.run_id {
            check_machine_code(run_id, "run_id")?;
        }
        if self.describe_counts.len() > MAX_REPRO_DIAGNOSTIC_CODES {
            return Err(Error::TooLarge(format!(
                "describe_counts exceeds {MAX_REPRO_DIAGNOSTIC_CODES} entries"
            )));
        }
        for verb in self.describe_counts.keys() {
            check_machine_code(verb, "describe_counts key")?;
        }
        if let Some(reason) = &self.stop_reason {
            check_machine_code(reason, "stop_reason")?;
        }
        Ok(())
    }
}

fn check_machine_code(code: &str, field: &str) -> Result<()> {
    if code.is_empty() {
        return Err(Error::Invalid(format!("{field} must not be empty")));
    }
    if code.len() > MAX_REPRO_DIAGNOSTIC_CODE_LEN {
        return Err(Error::TooLarge(format!(
            "{field} exceeds {MAX_REPRO_DIAGNOSTIC_CODE_LEN} bytes"
        )));
    }
    if !code
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
    {
        return Err(Error::Invalid(format!(
            "{field} must contain only ASCII machine-code characters (A-Z, a-z, 0-9, '_', '-', '.', ':')"
        )));
    }
    Ok(())
}
