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
use sparksmith_core::layout::LayoutCommand;
use sparksmith_core::layout::autoroute::strategy::{RoutingStrategy, plan_autoroute_with_strategy};
use sparksmith_core::layout::autoroute::{
    AutorouteBrief, AutorouteReport, ConnectReport, FanoutReport, FanoutRequest,
    RouteConnectRequest, RouteReport, RoutingProfile, TunePairsReport, TunePairsRequest,
    UnrouteReport, UnrouteRequest, plan_fanout, plan_route_connect, plan_tune_pairs,
    route_report_diagnosed, unroute,
};
use sparksmith_core::layout::fill::{FillCommand, RefillTarget};

/// Parameters for `layout.route_connect`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RouteConnectParams {
    #[serde(flatten)]
    pub request: RouteConnectRequest,
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
    /// When true, compute the route and return the report without modifying the board.
    #[serde(default)]
    pub dry_run: bool,
}

/// Reply for `layout.route_connect`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RouteConnectReply {
    pub revision: u64,
    pub report: ConnectReport,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// Parameters for `layout.unroute`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnrouteParams {
    #[serde(flatten)]
    pub request: UnrouteRequest,
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
    /// When true, report what would be removed without modifying the board.
    #[serde(default)]
    pub dry_run: bool,
}

/// Reply for `layout.unroute`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnrouteReply {
    pub revision: u64,
    pub report: UnrouteReport,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// Parameters for `layout.autoroute`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AutorouteParams {
    #[serde(flatten)]
    pub brief: AutorouteBrief,
    /// The document revision this request was prepared against.
    pub expected_revision: u64,
    /// When true, run the full autorouter on a fork and return the report
    /// without modifying the board.
    #[serde(default)]
    pub dry_run: bool,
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
        let (edits, report) = plan_route_connect(self.engine.project(), &params.request)?;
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
        let (objects, report) = unroute::plan(self.engine.project(), &params.request)?;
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
        let plan = match self.take_staged_autoroute(rev) {
            Some(staged) => staged,
            None => {
                let profile = load_profile(&params.brief.profile)?;
                let strategy = self.routing_strategy();
                plan_autoroute_with_strategy(
                    self.engine.project(),
                    &params.brief,
                    &profile,
                    strategy.as_ref(),
                )?
            }
        };

        if !params.dry_run {
            let mut ops: Vec<Operation> = Vec::new();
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
