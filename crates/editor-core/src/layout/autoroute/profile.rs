//! Routing cost weights and counted budgets, loaded as library data from
//! `library/routing/<id>.json` (`docs/design/autorouter.md` §5, decision 7).
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Cost weights and counted solver budgets for the autorouter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutingProfile {
    pub id: String,
    pub name: String,
    pub version: u32,
    /// Equivalent length penalty per single-ended layer-change via, mm.
    pub via_cost_mm: f64,
    /// Equivalent length penalty per differential-pair via pair, mm.
    pub pair_via_cost_mm: f64,
    /// Cost multiplier for routing on a reference plane / foreign pour layer.
    pub plane_layer_factor: f64,
    /// Cost multiplier for non-preferred layers when preferences are stated.
    pub non_preferred_layer_factor: f64,
    /// Multiplier (< 1.0) inside soft corridor portals.
    pub corridor_discount: f64,
    /// Multiplier (< 1.0) inside floorplan corridor portals.
    #[serde(default = "default_floorplan_corridor_discount")]
    pub floorplan_corridor_discount: f64,
    /// Multiplier (< 1.0) inside member floorplan Routing/Pour/Return area portals.
    #[serde(default = "default_floorplan_area_discount")]
    pub floorplan_area_discount: f64,
    /// Soft equivalent length penalty per via on a fast-lane corridor net, mm.
    #[serde(default = "default_fast_lane_via_cost_mm")]
    pub fast_lane_via_cost_mm: f64,
    /// Soft cost multiplier for non-member nets crossing a Quiet floorplan area.
    #[serde(default = "default_quiet_area_factor")]
    pub quiet_area_factor: f64,
    /// Soft cost multiplier for non-member nets crossing a KeepClear floorplan area.
    #[serde(default = "default_keep_clear_area_factor")]
    pub keep_clear_area_factor: f64,
    /// Soft cost multiplier for non-member nets crossing an Isolation floorplan area.
    #[serde(default = "default_isolation_area_factor")]
    pub isolation_area_factor: f64,
    /// Soft cost multiplier for non-member nets crossing a Reserve floorplan area.
    #[serde(default = "default_reserve_area_factor")]
    pub reserve_area_factor: f64,
    /// Steep soft penalty (mm) for crossing an adjacent reference-plane split
    /// when `needs_unbroken_reference` is not set as a hard rule.
    #[serde(default = "default_plane_split_penalty_mm")]
    pub plane_split_penalty_mm: f64,
    /// PathFinder history cost increment per overused portal round.
    pub history_increment: f64,
    /// PathFinder initial present-congestion cost multiplier.
    pub present_factor_initial: f64,
    /// PathFinder exponential growth per negotiation round.
    pub present_factor_growth: f64,
    /// PathFinder via-site history cost increment per overused via site.
    #[serde(default = "default_via_history_increment")]
    pub via_history_increment: f64,
    /// PathFinder via-site present-congestion multiplier.
    #[serde(default = "default_via_present_factor")]
    pub via_present_factor: f64,
    /// Maximum PathFinder global negotiation rounds.
    pub max_negotiation_rounds: usize,
    /// Maximum priority-search net-order permutations on stall.
    pub max_priority_retries: usize,
    /// Maximum selective rip-up and reroute rounds during detailed realization.
    pub max_ripup_rounds: usize,
    /// Counted A* expansion budget per connection.
    pub max_expansions_per_net: usize,
    /// Default per-connection layer-change via ceiling when neither net class
    /// nor brief overrides it.
    #[serde(default = "default_max_vias")]
    pub default_max_vias: u32,
    /// Default detour factor budget.
    pub detour_budget_default: f64,
    /// Maximum recursion depth for push-and-shove cascades.
    #[serde(default = "default_shove_max_depth")]
    pub shove_max_depth: usize,
    /// Maximum single pushes per shove attempt.
    #[serde(default = "default_shove_max_shoves")]
    pub shove_max_shoves: usize,
    /// Maximum collision queries per shove attempt.
    #[serde(default = "default_shove_max_probes")]
    pub shove_max_probes: usize,
    /// Maximum obstacle clusters walked around per walkaround attempt.
    #[serde(default = "default_walk_max_blocks")]
    pub walk_max_blocks: usize,
    /// Opt-in gate for experimental neural routing priors (`CondUNet` /
    /// `route-infer` and `L3a..L6` learned strategy models).
    ///
    /// Decision D1: `false` by default in all deterministic autoroute profiles
    /// so the default critical path runs pure deterministic exact math.
    #[serde(default)]
    pub experimental_neural_prior: bool,
    /// Enforce [`crate::model::stackup::LayerRole::Reference`] (`exclusive: true`)
    /// so foreign signal tracks are structurally forbidden on dedicated inner
    /// reference planes (e.g. L2 GND in 4-layer stackups).
    #[serde(default = "default_exclusive_reference_planes")]
    pub exclusive_reference_planes: bool,
}

impl Default for RoutingProfile {
    fn default() -> Self {
        Self {
            id: "default".into(),
            name: "Default".into(),
            version: 1,
            via_cost_mm: 4.5,
            pair_via_cost_mm: 12.0,
            plane_layer_factor: 3.5,
            non_preferred_layer_factor: 1.6,
            corridor_discount: 0.7,
            floorplan_corridor_discount: default_floorplan_corridor_discount(),
            floorplan_area_discount: default_floorplan_area_discount(),
            fast_lane_via_cost_mm: default_fast_lane_via_cost_mm(),
            quiet_area_factor: default_quiet_area_factor(),
            keep_clear_area_factor: default_keep_clear_area_factor(),
            isolation_area_factor: default_isolation_area_factor(),
            reserve_area_factor: default_reserve_area_factor(),
            plane_split_penalty_mm: default_plane_split_penalty_mm(),
            history_increment: 4.0,
            present_factor_initial: 1.5,
            present_factor_growth: 1.4,
            via_history_increment: default_via_history_increment(),
            via_present_factor: default_via_present_factor(),
            max_negotiation_rounds: 12,
            max_priority_retries: 4,
            max_ripup_rounds: 6,
            max_expansions_per_net: 24_000,
            default_max_vias: default_max_vias(),
            detour_budget_default: 2.2,
            shove_max_depth: default_shove_max_depth(),
            shove_max_shoves: default_shove_max_shoves(),
            shove_max_probes: default_shove_max_probes(),
            walk_max_blocks: default_walk_max_blocks(),
            experimental_neural_prior: false,
            exclusive_reference_planes: default_exclusive_reference_planes(),
        }
    }
}

fn default_exclusive_reference_planes() -> bool {
    true
}

fn default_floorplan_corridor_discount() -> f64 {
    0.55
}

fn default_floorplan_area_discount() -> f64 {
    0.85
}

fn default_fast_lane_via_cost_mm() -> f64 {
    25.0
}

fn default_quiet_area_factor() -> f64 {
    4.0
}

fn default_keep_clear_area_factor() -> f64 {
    6.0
}

fn default_isolation_area_factor() -> f64 {
    5.0
}

fn default_reserve_area_factor() -> f64 {
    2.5
}

fn default_plane_split_penalty_mm() -> f64 {
    40.0
}

fn default_via_history_increment() -> f64 {
    3.0
}

fn default_via_present_factor() -> f64 {
    2.0
}

fn default_max_vias() -> u32 {
    8
}

fn default_shove_max_depth() -> usize {
    8
}

fn default_shove_max_shoves() -> usize {
    96
}

fn default_shove_max_probes() -> usize {
    1_500
}

fn default_walk_max_blocks() -> usize {
    24
}
