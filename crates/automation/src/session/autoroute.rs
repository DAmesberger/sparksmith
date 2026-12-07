//! Session handlers for goal-directed routing (`layout.route_connect`) and
//! copper rip-up (`layout.unroute`).
//!
//! Both plan purely in `sparksmith-core` and commit their copper edits through
//! `Engine::apply` (`layout.route_apply` / `layout.delete_objects`) as one undo
//! step, returning structured reports (including cut/blocker diagnostics)
//! without altering the global `Outcome` union.
use super::Session;
use crate::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::Operation;
use sparksmith_core::layout::LayoutCommand;
use sparksmith_core::layout::autoroute::{
    ConnectReport, RouteConnectRequest, UnrouteReport, UnrouteRequest, plan_route_connect, unroute,
};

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
}
