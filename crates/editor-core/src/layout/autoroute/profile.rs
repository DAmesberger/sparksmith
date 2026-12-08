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
    /// PathFinder history cost increment per overused portal round.
    pub history_increment: f64,
    /// PathFinder initial present-congestion cost multiplier.
    pub present_factor_initial: f64,
    /// PathFinder exponential growth per negotiation round.
    pub present_factor_growth: f64,
    /// Maximum PathFinder global negotiation rounds.
    pub max_negotiation_rounds: usize,
    /// Maximum priority-search net-order permutations on stall.
    pub max_priority_retries: usize,
    /// Maximum selective rip-up and reroute rounds during detailed realization.
    pub max_ripup_rounds: usize,
    /// Counted A* expansion budget per connection.
    pub max_expansions_per_net: usize,
    /// Default detour factor budget.
    pub detour_budget_default: f64,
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
            history_increment: 4.0,
            present_factor_initial: 1.5,
            present_factor_growth: 1.4,
            max_negotiation_rounds: 12,
            max_priority_retries: 4,
            max_ripup_rounds: 6,
            max_expansions_per_net: 24_000,
            detour_budget_default: 2.2,
        }
    }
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
