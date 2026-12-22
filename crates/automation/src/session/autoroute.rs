//! Session handlers for goal-directed routing (`layout.route_connect`),
//! copper rip-up (`layout.unroute`), whole-board negotiated autorouting
//! (`layout.autoroute`), and routing status reporting (`layout.route_report`).
//!
//! All mutating entries plan purely in `sparksmith-core` and commit their
//! copper edits through `Engine::apply` / `Engine::apply_all` (`layout.route_apply`,
//! `layout.delete_objects`, `fill.refill`) as one atomic undo step, returning
//! structured reports without altering the global `Outcome` union.
use super::Session;
use crate::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::Operation;
use sparksmith_core::ids::{Endpoint, Id};
use sparksmith_core::layout::LayoutCommand;
use sparksmith_core::layout::autoroute::prior::PriorTuningConfig;
use sparksmith_core::layout::autoroute::strategy::{RoutingStrategy, plan_autoroute_with_strategy};
use sparksmith_core::layout::autoroute::{
    AutorouteBrief, AutorouteReport, ConnectReport, FanoutReport, FanoutRequest, NetBrief,
    RouteConnectRequest, RouteReport, RoutingProfile, TunePairsReport, TunePairsRequest,
    UnrouteReport, UnrouteRequest, plan_fanout, plan_route_connect, plan_tune_pairs,
    route_report_diagnosed, unroute,
};
use sparksmith_core::layout::fill::{FillCommand, RefillTarget};
use sparksmith_core::layout::router::RouteMode;
use sparksmith_core::model::CopperLayer;
use sparksmith_core::rules::signal::{DiffPairId, RoutingStage};
use std::collections::BTreeMap;

/// Target net/pair and optional terminal endpoints for `layout.route_connect`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteConnectTarget {
    /// Route one single-ended net (mutually exclusive with `pair`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<Id>,
    /// Route a differential pair (mutually exclusive with `net`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<DiffPairId>,
    /// Optional start terminal; when paired with `to`, routes only that connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Endpoint>,
    /// Optional end terminal (requires `from`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Endpoint>,
}

/// Optional width, layer, corridor, budget, and mode constraints for `layout.route_connect`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteConnectConstraints {
    /// Optional track width override, mm (defaults to the net class / rules).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f64>,
    /// Soft layer preference (hard restrictions come from the net class).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefer_layers: Vec<CopperLayer>,
    /// Soft corridor hints naming portals as returned by `layout.route_space`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corridor: Vec<String>,
    /// Maximum layer-change vias allowed per connection (bounded by net class).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vias: Option<u32>,
    /// Maximum detour factor accepted (at least 1.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_detour: Option<f64>,
    /// Detailed routing mode (`shove` default, or `walkaround` / `ignore`).
    #[serde(default)]
    pub mode: RouteMode,
}

/// Parameters for `layout.route_connect`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteConnectParams {
    /// Net, pair, or terminal pair to connect.
    #[serde(default)]
    pub target: RouteConnectTarget,
    /// Optional width, layer, corridor, via/detour limits, and routing mode.
    #[serde(default)]
    pub constraints: RouteConnectConstraints,
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
    /// When true, compute the route and return the report without modifying the board.
    #[serde(default)]
    pub dry_run: bool,
}

impl RouteConnectParams {
    /// Convert grouped parameters to the core [`RouteConnectRequest`].
    pub fn to_request(&self) -> RouteConnectRequest {
        RouteConnectRequest {
            net: self.target.net,
            pair: self.target.pair,
            from: self.target.from,
            to: self.target.to,
            width: self.constraints.width,
            prefer_layers: self.constraints.prefer_layers.clone(),
            corridor: self.constraints.corridor.clone(),
            max_vias: self.constraints.max_vias,
            max_detour: self.constraints.max_detour,
            mode: self.constraints.mode,
        }
    }

    /// Construct grouped parameters from a core [`RouteConnectRequest`].
    pub fn from_request(
        request: RouteConnectRequest,
        expected_revision: u64,
        dry_run: bool,
    ) -> Self {
        Self {
            target: RouteConnectTarget {
                net: request.net,
                pair: request.pair,
                from: request.from,
                to: request.to,
            },
            constraints: RouteConnectConstraints {
                width: request.width,
                prefer_layers: request.prefer_layers,
                corridor: request.corridor,
                max_vias: request.max_vias,
                max_detour: request.max_detour,
                mode: request.mode,
            },
            expected_revision,
            dry_run,
        }
    }
}

/// Reply for `layout.route_connect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RouteConnectReply {
    pub revision: u64,
    pub report: ConnectReport,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// Target selection for `layout.unroute`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnrouteTarget {
    /// Nets whose unlocked tracks and vias to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<Id>,
    /// Differential pair whose unlocked tracks and vias to remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<DiffPairId>,
    /// Specific unlocked track ids to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<Id>,
    /// Specific unlocked via ids to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vias: Vec<Id>,
    /// Remove all unlocked tracks and vias on the board.
    #[serde(default)]
    pub all: bool,
}

/// Parameters for `layout.unroute`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnrouteParams {
    /// Nets, pair, explicit object ids, or whole board to unroute.
    #[serde(default)]
    pub target: UnrouteTarget,
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
    /// When true, report what would be removed without modifying the board.
    #[serde(default)]
    pub dry_run: bool,
}

impl UnrouteParams {
    /// Convert grouped parameters to the core [`UnrouteRequest`].
    pub fn to_request(&self) -> UnrouteRequest {
        UnrouteRequest {
            nets: self.target.nets.clone(),
            pair: self.target.pair,
            tracks: self.target.tracks.clone(),
            vias: self.target.vias.clone(),
            all: self.target.all,
        }
    }

    /// Construct grouped parameters from a core [`UnrouteRequest`].
    pub fn from_request(request: UnrouteRequest, expected_revision: u64, dry_run: bool) -> Self {
        Self {
            target: UnrouteTarget {
                nets: request.nets,
                pair: request.pair,
                tracks: request.tracks,
                vias: request.vias,
                all: request.all,
            },
            expected_revision,
            dry_run,
        }
    }
}

/// Reply for `layout.unroute`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnrouteReply {
    pub revision: u64,
    pub report: UnrouteReport,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

fn default_profile_id() -> String {
    "default".into()
}

fn default_true() -> bool {
    true
}

/// Net subset, routing profile, and per-net preferences for `layout.autoroute`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutorouteTarget {
    /// Optional subset of net ids to route; empty means all open nets on the board.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nets: Vec<Id>,
    /// Routing profile id from `library/routing/<id>.json` (default `"default"`).
    #[serde(default = "default_profile_id")]
    pub profile: String,
    /// Per-net soft preferences (keyed by net id string or net name).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prefer: BTreeMap<String, NetBrief>,
}

impl Default for AutorouteTarget {
    fn default() -> Self {
        Self {
            nets: Vec::new(),
            profile: default_profile_id(),
            prefer: BTreeMap::new(),
        }
    }
}

/// Via, detour, and routing-mode limits for `layout.autoroute`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutorouteLimits {
    /// Default via budget per connection (also bounded by net class).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_vias: Option<u32>,
    /// Default detour budget over straight-line length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_detour: Option<f64>,
    /// Detailed routing mode passed to `router::plan` / `pair_plan`.
    #[serde(default)]
    pub mode: RouteMode,
}

/// Rip-up, pour-refill, and floorplan guidance toggles for `layout.autoroute`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutorouteBehavior {
    /// When true, unroute existing unlocked copper on targeted nets before routing.
    #[serde(default)]
    pub rip_up_existing: bool,
    /// When true (the default), refill stale copper pours after routing.
    #[serde(default = "default_true")]
    pub refill_pours: bool,
    /// When true (the default), steer routing using floorplan hints as soft preferences.
    #[serde(default = "default_true")]
    pub prefer_floorplan: bool,
    /// When true, allow function-aware pin swaps on unlocked
    /// non-strapping pins with atomic schematic backpropagation.
    /// Defaults to `false` (opt-in).
    #[serde(default)]
    pub allow_pin_swap: bool,
}

impl Default for AutorouteBehavior {
    fn default() -> Self {
        Self {
            rip_up_existing: false,
            refill_pours: true,
            prefer_floorplan: true,
            allow_pin_swap: false,
        }
    }
}

/// Monotonic pipeline stage bounds for resumable `layout.autoroute` runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutorouteStages {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_stage: Option<RoutingStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_stage: Option<RoutingStage>,
}

/// Optional learned portal-prior model and tuning overrides for `layout.autoroute`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutoroutePrior {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning: Option<PriorTuningConfig>,
}

/// Parameters for `layout.autoroute`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutorouteParams {
    /// Target nets, routing profile, and per-net preferences.
    #[serde(default)]
    pub target: AutorouteTarget,
    /// Via, detour, and routing-mode limits.
    #[serde(default)]
    pub limits: AutorouteLimits,
    /// Rip-up, pour-refill, and floorplan steering toggles.
    #[serde(default)]
    pub behavior: AutorouteBehavior,
    /// Optional start/end routing pipeline stages.
    #[serde(default)]
    pub stages: AutorouteStages,
    /// Optional learned routing prior model and tuning.
    #[serde(default)]
    pub prior: AutoroutePrior,
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
    /// When true, run the full autorouter on a fork and return the report
    /// without modifying the board.
    #[serde(default)]
    pub dry_run: bool,
}

impl AutorouteParams {
    /// Convert grouped parameters into the core [`AutorouteBrief`].
    pub fn to_brief(&self) -> AutorouteBrief {
        AutorouteBrief {
            nets: self.target.nets.clone(),
            profile: self.target.profile.clone(),
            prefer: self.target.prefer.clone(),
            max_vias: self.limits.max_vias,
            max_detour: self.limits.max_detour,
            rip_up_existing: self.behavior.rip_up_existing,
            refill_pours: self.behavior.refill_pours,
            prefer_floorplan: self.behavior.prefer_floorplan,
            allow_pin_swap: self.behavior.allow_pin_swap,
            mode: self.limits.mode,
            prior_model: self.prior.model.clone(),
            prior_tuning: self.prior.tuning.clone(),
            from_stage: self.stages.from_stage,
            through_stage: self.stages.through_stage,
        }
    }

    /// Construct grouped parameters from a core [`AutorouteBrief`].
    pub fn from_brief(brief: AutorouteBrief, expected_revision: u64, dry_run: bool) -> Self {
        Self {
            target: AutorouteTarget {
                nets: brief.nets,
                profile: brief.profile,
                prefer: brief.prefer,
            },
            limits: AutorouteLimits {
                max_vias: brief.max_vias,
                max_detour: brief.max_detour,
                mode: brief.mode,
            },
            behavior: AutorouteBehavior {
                rip_up_existing: brief.rip_up_existing,
                refill_pours: brief.refill_pours,
                prefer_floorplan: brief.prefer_floorplan,
                allow_pin_swap: brief.allow_pin_swap,
            },
            stages: AutorouteStages {
                from_stage: brief.from_stage,
                through_stage: brief.through_stage,
            },
            prior: AutoroutePrior {
                model: brief.prior_model,
                tuning: brief.prior_tuning,
            },
            expected_revision,
            dry_run,
        }
    }
}

/// Reply for `layout.autoroute`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AutorouteReply {
    pub revision: u64,
    pub report: AutorouteReport,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// Parameters for `layout.route_report`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteReportParams {}

/// Parameters for `layout.tune_pairs`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TunePairsParams {
    #[serde(flatten)]
    pub request: TunePairsRequest,
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
}

/// Reply for `layout.tune_pairs`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TunePairsReply {
    pub revision: u64,
    pub report: TunePairsReport,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// Parameters for `layout.fanout`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FanoutParams {
    #[serde(flatten)]
    pub request: FanoutRequest,
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
}

/// Reply for `layout.fanout`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FanoutReply {
    pub revision: u64,
    pub report: FanoutReport,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

impl Session {
    pub(super) fn route_connect(&mut self, params: RouteConnectParams) -> Result<Value> {
        let rev = params.expected_revision;
        if rev != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: rev,
                actual: self.engine.revision(),
            }));
        }
        self.engine.project().rules.require()?;
        let request = params.to_request();
        let (edits, report) = plan_route_connect(self.engine.project(), &request)?;
        if !params.dry_run
            && let Some(edits) = edits
        {
            self.engine
                .apply(rev, Operation::Layout(LayoutCommand::ApplyRoute { edits }))?;
        }
        Ok(serde_json::to_value(RouteConnectReply {
            revision: self.engine.revision(),
            report,
            dry_run: params.dry_run,
        })?)
    }

    pub(super) fn unroute(&mut self, params: UnrouteParams) -> Result<Value> {
        let rev = params.expected_revision;
        if rev != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: rev,
                actual: self.engine.revision(),
            }));
        }
        let request = params.to_request();
        let (objects, report) = unroute::plan(self.engine.project(), &request)?;
        if !params.dry_run && (!objects.tracks.is_empty() || !objects.vias.is_empty()) {
            self.engine.apply(
                rev,
                Operation::Layout(LayoutCommand::DeleteObjects { objects }),
            )?;
        }
        Ok(serde_json::to_value(UnrouteReply {
            revision: self.engine.revision(),
            report,
            dry_run: params.dry_run,
        })?)
    }

    pub(super) fn routing_strategy(&self) -> Option<RoutingStrategy> {
        match &self.shipped {
            Some(shipped) => sparksmith_io::shipped::load_routing_strategy_from(shipped),
            None => sparksmith_io::shipped::load_routing_strategy(),
        }
    }

    pub(super) fn autoroute(&mut self, params: AutorouteParams) -> Result<Value> {
        let rev = params.expected_revision;
        if rev != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: rev,
                actual: self.engine.revision(),
            }));
        }
        self.engine.project().rules.require()?;
        let brief = params.to_brief();
        let plan = match self.take_staged_autoroute(rev) {
            Some(staged) => staged,
            None => {
                let profile = load_profile(&brief.profile)?;
                let strategy = self.routing_strategy();
                plan_autoroute_with_strategy(
                    self.engine.project(),
                    &brief,
                    &profile,
                    strategy.as_ref(),
                )?
            }
        };

        if !params.dry_run {
            let mut ops: Vec<Operation> = Vec::new();
            for request in plan.pin_swaps {
                ops.push(Operation::Layout(LayoutCommand::PinSwap { request }));
            }
            if !plan.removed_vias.vias.is_empty() || !plan.removed_vias.tracks.is_empty() {
                ops.push(Operation::Layout(LayoutCommand::DeleteObjects {
                    objects: plan.removed_vias,
                }));
            }
            let has_edits = !plan.edits.add.is_empty()
                || !plan.edits.replace.is_empty()
                || !plan.edits.remove.is_empty()
                || !plan.edits.vias.is_empty()
                || !plan.edits.move_vias.is_empty();
            if has_edits {
                ops.push(Operation::Layout(LayoutCommand::ApplyRoute {
                    edits: plan.edits,
                }));
            }
            if plan.refill_pours && !self.engine.project().fills.is_empty() {
                ops.push(Operation::Fill(FillCommand::Refill {
                    target: RefillTarget::Stale,
                }));
            }
            if !ops.is_empty() {
                self.engine.apply_all_hosted(rev, ops, Default::default())?;
            }
        }

        Ok(serde_json::to_value(AutorouteReply {
            revision: self.engine.revision(),
            report: plan.report,
            dry_run: params.dry_run,
        })?)
    }

    pub(super) fn route_report(&self) -> Result<Value> {
        let profile = load_profile("default").unwrap_or_default();
        let report: RouteReport = route_report_diagnosed(self.engine.project(), &profile);
        Ok(serde_json::to_value(report)?)
    }

    /// Execute `layout.tune_pairs`: tune differential-pair skew and inter-net
    /// `LengthGroup` targets (prioritizing `AreaUse::Reserve`), committing as
    /// one atomic undo step when `!dry_run`.
    pub fn tune_pairs(&mut self, params: TunePairsParams) -> Result<Value> {
        let rev = params.expected_revision;
        if rev != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: rev,
                actual: self.engine.revision(),
            }));
        }
        self.engine.project().rules.require()?;
        let plan = plan_tune_pairs(self.engine.project(), &params.request)?;
        let has_edits = !plan.edits.add.is_empty()
            || !plan.edits.replace.is_empty()
            || !plan.edits.remove.is_empty();
        if !params.request.dry_run && has_edits {
            self.engine.apply(
                rev,
                Operation::Layout(LayoutCommand::ApplyRoute { edits: plan.edits }),
            )?;
        }
        Ok(serde_json::to_value(TunePairsReply {
            revision: self.engine.revision(),
            report: plan.report,
            dry_run: params.request.dry_run,
        })?)
    }

    /// Execute `layout.fanout`: deterministic Yan-Wong MCF escape fanout for
    /// fine-pitch perimeter and BGA pad arrays, committing as one atomic undo
    /// step when `!dry_run`.
    pub fn fanout(&mut self, params: FanoutParams) -> Result<Value> {
        let rev = params.expected_revision;
        if rev != self.engine.revision() {
            return Err(crate::Error::Document(sparksmith_core::Error::Stale {
                expected: rev,
                actual: self.engine.revision(),
            }));
        }
        self.engine.project().rules.require()?;
        let plan = plan_fanout(self.engine.project(), &params.request)?;
        let has_edits = !plan.edits.add.is_empty()
            || !plan.edits.replace.is_empty()
            || !plan.edits.vias.is_empty();
        if !params.request.dry_run && has_edits {
            self.engine.apply(
                rev,
                Operation::Layout(LayoutCommand::ApplyRoute { edits: plan.edits }),
            )?;
        }
        Ok(serde_json::to_value(FanoutReply {
            revision: self.engine.revision(),
            report: plan.report,
            dry_run: params.request.dry_run,
        })?)
    }
}

fn load_profile(id: &str) -> Result<RoutingProfile> {
    match sparksmith_io::shipped::load_routing_profile(id) {
        Ok(profile) => Ok(profile),
        Err(err) if id == "default" => {
            // Allow headless tests running outside a shipped-library checkout
            // to fall back to the default profile parameters cleanly.
            let _ = err;
            Ok(RoutingProfile::default())
        }
        Err(err) => Err(crate::Error::File(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::AutorouteBehavior;

    #[test]
    fn autoroute_behavior_defaults_allow_pin_swap_off() -> std::result::Result<(), serde_json::Error>
    {
        assert!(!AutorouteBehavior::default().allow_pin_swap);
        let parsed: AutorouteBehavior = serde_json::from_str("{}")?;
        assert!(!parsed.allow_pin_swap);
        Ok(())
    }
}
