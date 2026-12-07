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
            via_cost_mm: 10.0,
            pair_via_cost_mm: 22.0,
            plane_layer_factor: 3.5,
            non_preferred_layer_factor: 1.6,
            corridor_discount: 0.7,
            history_increment: 4.0,
            present_factor_initial: 1.5,
            present_factor_growth: 1.4,
            max_negotiation_rounds: 12,
            max_priority_retries: 4,
            max_ripup_rounds: 6,
            max_expansions_per_net: 24_000,
            detour_budget_default: 3.0,
        }
    }
}
